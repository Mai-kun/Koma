// Keep debug builds attached to a terminal. Packaged GUI launches must not
// allocate a console. Explicitly redirected diagnostic streams still work.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod animation;
mod archive;
#[cfg(windows)]
mod associations;
mod audio;
mod batch;
mod clipboard;
mod collection;
mod diagnostics;
mod dialog;
mod equalizer;
mod export_tools;
mod export_ui;
mod files;
mod gallery;
mod history;
mod image_editor;
mod image_mailbox;
mod image_preferences;
mod input;
mod inspector;
mod latest;
mod profile;
mod shortcuts;
mod window_state;
use inspector::{info_rows_to_text, refresh_info_panel};
mod media;
mod paths;
mod player;
mod playlists;
mod preferences;
mod presets;
mod preview;
mod prof;
mod render;
mod resources;
mod router;
mod settings;
mod storage;
#[cfg(any(windows, target_os = "linux"))]
mod transport;
#[cfg(windows)]
mod updates;
mod video_export;
mod video_tools;

use slint::{Model, SharedString};
slint::include_modules!();

use video_tools::VideoEdits;

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use winit::window::{Cursor, CursorIcon};

/// Канал декодирования: рабочий поток -> UI-поток (изображения и обложки).
type DecodeResult = anyhow::Result<render::image_pass::DecodedImage>;

/// Позднее связывание замыканий запуска (open_path нужен до определения
/// audio_poll, а тот - до заполнения слота).
type LateFnSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
/// Called before controller mutations; the late slot avoids an ownership
/// cycle with open/close guards defined before the audio poll is installed.
fn fence_gapless(slot: &LateFnSlot) {
    let action = slot.borrow().clone();
    if let Some(action) = action {
        action();
    }
}

/// Слот с аргументом: позднее связывание open_image(PathBuf) для слайдшоу.
type LatePathFnSlot = Rc<RefCell<Option<Rc<dyn Fn(PathBuf)>>>>;

/// Открыть файл через диалог (кнопка HUD / клавиша O).
///
/// Первый фильтр - объединённый «Все медиафайлы»: он выбирается в проводнике
/// по умолчанию (первый в списке у всех бэкендов - zenity/kdialog/GTK/rfd),
/// чтобы сразу были видны и видео, и аудио, и картинки. Расширения - те же
/// константы, что и в `router::classify` (единый источник истины).
fn pick_files() -> Vec<PathBuf> {
    let all_exts: Vec<&str> = router::VIDEO_EXTS
        .iter()
        .chain(router::AUDIO_EXTS)
        .chain(router::IMAGE_EXTS)
        .chain(router::PLAYLIST_EXTS)
        .copied()
        .collect();
    let paths = dialog::pick_files(
        "Открыть медиафайлы",
        &[
            ("Все медиафайлы", all_exts.as_slice()),
            ("Изображения", router::IMAGE_EXTS),
            ("Аудио", router::AUDIO_EXTS),
            ("Видео", router::VIDEO_EXTS),
            ("Плейлисты", router::PLAYLIST_EXTS),
        ],
    );
    if paths.is_empty() {
        tracing::info!(target: "app", "диалог открытия файла отменён");
    }
    paths
}

fn seek_target_us(seconds: f32, duration_us: u64) -> u64 {
    let target = (f64::from(seconds.max(0.0)) * 1.0e6).round() as u64;
    if duration_us == 0 {
        target
    } else {
        target.min(duration_us - 1)
    }
}

#[test]
fn timeline_seek_clamps_before_exact_video_end() {
    assert_eq!(seek_target_us(-0.2, 1_000), 0);
    assert_eq!(seek_target_us(2.5, 0), 2_500_000);
    assert_eq!(seek_target_us(36_000.0, 35_999_999_999), 35_999_999_998);
    assert_eq!(seek_target_us(1.0, 1), 0);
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

fn chapter_rows(ui: &MainWindow, info: &media::video_dec::VideoInfo) {
    ui.set_chapters_open(false);
    let labels: Vec<SharedString> = info
        .chapters
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let stamp = |t| format!("{}.{:03}", fmt_time(t), t / 1000 % 1000);
            let end = c
                .end_us
                .map(|e| format!(" – {}", stamp(e)))
                .unwrap_or_default();
            let title = if c.title.is_empty() {
                format!("Глава {}", i + 1)
            } else {
                c.title.clone()
            };
            format!("{}{}   {}", stamp(c.start_us), end, title).into()
        })
        .collect();
    if !labels.is_empty() {
        tracing::info!(target:"video", count=labels.len(),"chapters");
    }
    ui.set_chapter_labels(slint::ModelRc::new(slint::VecModel::from(labels)));
    let marks: Vec<f32> = info
        .chapters
        .iter()
        .take(256)
        .map(|c| c.start_us as f32 / 1e6)
        .collect();
    ui.set_chapter_marks(slint::ModelRc::new(slint::VecModel::from(marks)));
}

/// Формат времени «MM:SS.ms» из секунд.
fn fmt_time_ms(sec: f64) -> String {
    let ticks = (sec.max(0.0) * 100.0).round() as u64;
    format!(
        "{:02}:{:02}.{:02}",
        ticks / 6000,
        ticks / 100 % 60,
        ticks % 100
    )
}

fn parse_time_ms(s: &str) -> Option<f64> {
    let s = s.trim();
    let result = if let Some((minutes, seconds)) = s.split_once(':') {
        let minutes = minutes.parse::<u64>().ok()?;
        let seconds = seconds.parse::<f64>().ok()?;
        if !(0.0..60.0).contains(&seconds) {
            return None;
        }
        minutes as f64 * 60.0 + seconds
    } else {
        s.parse::<f64>().ok()?
    };
    (result.is_finite() && result >= 0.0).then_some(result)
}

#[test]
fn edit_times_carry_rounding_and_reject_invalid_bounds() {
    assert_eq!(fmt_time_ms(59.999), "01:00.00");
    assert_eq!(parse_time_ms("02:01.25"), Some(121.25));
    for input in ["NaN", "inf", "-1", "1:60", "1:NaN", "1:-2"] {
        assert_eq!(parse_time_ms(input), None);
    }
}

/// Синхронизация состояния аудио-редактора с UI.
fn sync_audio_edit_ui(ui: &MainWindow, history: &audio::edit::AudioEditHistory, duration_sec: f64) {
    let cur = history.current();
    let s_ratio = if duration_sec > 0.0 {
        (cur.trim_start_sec / duration_sec).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let e_ratio = if duration_sec > 0.0 {
        (cur.trim_end_sec / duration_sec).clamp(0.0, 1.0) as f32
    } else {
        1.0
    };
    ui.set_audio_edit_trim_start(s_ratio);
    ui.set_audio_edit_trim_end(e_ratio);
    ui.set_audio_edit_start_text(fmt_time_ms(cur.trim_start_sec).into());
    ui.set_audio_edit_end_text(fmt_time_ms(cur.trim_end_sec).into());
    ui.set_audio_edit_duration_text(
        fmt_time_ms((cur.trim_end_sec - cur.trim_start_sec).max(0.0)).into(),
    );
    ui.set_audio_edit_fade_in((cur.fade_in_sec / 10.0).clamp(0.0, 1.0) as f32);
    ui.set_audio_edit_fade_in_text(format!("{:.2} с", cur.fade_in_sec).into());
    ui.set_audio_edit_fade_out((cur.fade_out_sec / 10.0).clamp(0.0, 1.0) as f32);
    ui.set_audio_edit_fade_out_text(format!("{:.2} с", cur.fade_out_sec).into());
    ui.set_audio_edit_gain(((cur.gain_db + 24.0) / 48.0).clamp(0.0, 1.0) as f32);
    ui.set_audio_edit_gain_text(format!("{:+.1} dB", cur.gain_db).into());
    ui.set_audio_edit_include_eq_speed(cur.include_eq_and_speed);
    ui.set_audio_edit_can_undo(history.can_undo());
    ui.set_audio_edit_can_redo(history.can_redo());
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
    External(String),
}

/// Предпочтения воспроизведения видео (дорожки + состояние контейнера).
#[derive(Debug, Clone, Default)]
struct VideoPrefs {
    /// Выбранная аудиодорожка (индекс потока; None - лучшая).
    audio: Option<Option<usize>>,
    /// Выбранные субтитры.
    sub: SubSelection,
    /// Аудио- и субтитровые дорожки текущего контейнера.
    audio_streams: Vec<media::video_dec::StreamInfo>,
    sub_streams: Vec<media::video_dec::StreamInfo>,
    /// Внешний субтитровый файл найден.
    external_names: Vec<String>,
    /// Текущий путь видео (для переоткрытия при смене дорожки).
    path: Option<PathBuf>,
}

impl VideoPrefs {
    /// Опции открытия из текущих предпочтений.
    fn to_options(&self) -> media::video_dec::VideoOpenOptions {
        media::video_dec::VideoOpenOptions {
            hwaccel: settings::global().hwaccel(),
            audio_pref: self.audio,
            external_pref: match &self.sub {
                SubSelection::External(name) => Some(name.clone()),
                _ => None,
            },
            sub_pref: match self.sub {
                SubSelection::Auto => None,
                SubSelection::Off | SubSelection::External(_) => Some(None),
                SubSelection::Container(i) => Some(Some(i)),
            },
        }
    }

    fn audio_row(&self) -> i32 {
        match self.audio {
            None => 0,
            Some(None) => 1,
            Some(Some(idx)) => self
                .audio_streams
                .iter()
                .position(|s| s.index == idx)
                .map_or(0, |p| p as i32 + 2),
        }
    }

    fn select_audio(&mut self, row: i32) -> bool {
        let choice = match row {
            0 => None,
            1 => Some(None),
            n if n >= 2 => {
                let Some(s) = self.audio_streams.get((n - 2) as usize) else {
                    return false;
                };
                Some(Some(s.index))
            }
            _ => return false,
        };
        if choice == self.audio {
            return false;
        }
        self.audio = choice;
        true
    }

    fn audio_label(&self, info: &media::video_dec::StreamInfo) -> String {
        let mut parts = vec![format!("#{}", info.index)];
        let lang = info.language.trim();
        if !lang.is_empty()
            && lang.len() <= 32
            && !lang.eq_ignore_ascii_case("und")
            && lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            parts.push(format!("[{lang}]"));
        }
        if info.is_default {
            parts.push("по умолч.".into());
        }
        if info.is_forced {
            parts.push("принуд.".into());
        }
        if !info.title.is_empty() {
            parts.push(
                info.title
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(48)
                    .collect(),
            );
        }
        if !info.codec.is_empty() {
            parts.push(info.codec.clone());
        }
        if info.channels > 0 {
            parts.push(format!("{} кан.", info.channels));
            if !info.layout.is_empty() {
                parts.push(info.layout.clone());
            }
        }
        if info.sample_rate > 0 {
            parts.push(format!("{} Гц", info.sample_rate));
        }
        if let Some(rate) = info.bitrate_bps {
            parts.push(format!("{} кбит/с", rate / 1000));
        }
        parts.join(" ")
    }
}

#[test]
fn audio_choices_preserve_container_indexes_and_explicit_silence() {
    let mut prefs = VideoPrefs::default();
    let track = media::video_dec::StreamInfo {
        index: 7,
        title: "Commentary".into(),
        language: "und".into(),
        codec: "aac".into(),
        sample_rate: 44100,
        channels: 2,
        layout: "stereo".into(),
        bitrate_bps: None,
        is_default: true,
        is_forced: false,
    };
    let label = prefs.audio_label(&track);
    assert!(label.contains("44100") && label.contains("stereo") && !label.contains("und"));
    prefs.audio_streams.push(track);
    assert_eq!(prefs.audio_row(), 0);
    assert!(prefs.select_audio(2));
    assert_eq!(prefs.audio, Some(Some(7)));
    assert_eq!(prefs.audio_row(), 2);
    assert!(!prefs.select_audio(2));
    assert!(!prefs.select_audio(3));
    assert_eq!(prefs.audio, Some(Some(7)));
    assert!(prefs.select_audio(1));
    assert_eq!(prefs.audio, Some(None));
    assert!(prefs.select_audio(0));
    assert_eq!(prefs.audio, None);
}

/// Текущий медиафайл (путь + вид) - источник характеристик для панели «ⓘ».
type CurrentMedia = Rc<RefCell<Option<(PathBuf, router::MediaKind)>>>;

/// Характеристики аудиодорожки из события `Started` (аудио-файлы и аудио
/// из видео-контейнера).
type AudioInfoSlot = Rc<RefCell<Option<media::audio_dec::TrackInfo>>>;

/// Жест драга кропа: `start_rect + delta` (рамка не скачет при захвате).
#[derive(Clone, Copy)]
struct VideoCropDrag {
    handle: video_tools::CropHandle,
    start: video_tools::Rect,
    start_x: f32,
    start_y: f32,
}

/// Слайдеры панели «Цвет видео» из текущего состояния правок:
/// позиции 0..1 и тексты значений (индексы = video_tools::COLOR_FIELDS).
fn video_color_models(edits: &VideoEdits) -> (Vec<f32>, Vec<SharedString>) {
    let mut vals = Vec::with_capacity(video_tools::COLOR_FIELDS);
    let mut texts = Vec::with_capacity(video_tools::COLOR_FIELDS);
    for f in 0..video_tools::COLOR_FIELDS {
        vals.push(video_tools::color_field_pos(&edits.color, f));
        texts.push(video_tools::color_field_text(&edits.color, f).into());
    }
    (vals, texts)
}

/// Синхронизация стека правок видео: VideoPass (GPU-предпросмотр) + свойства
/// UI. При открытом кропе рендер идёт БЕЗ кропа (рамка оверлея показывает
/// регион; применённый кроп виден после «Применить» — без скачка размера).
fn minimap_result_current(
    answer_epoch: u64,
    epoch: u64,
    playing: bool,
    same_context: bool,
    same_frame: bool,
) -> bool {
    answer_epoch == epoch && if playing { same_context } else { same_frame }
}

#[test]
fn minimap_rejects_reopened_popup_seek_or_paused_other_frame() {
    assert!(!minimap_result_current(5, 6, true, true, true));
    assert!(!minimap_result_current(6, 6, true, false, false));
    assert!(!minimap_result_current(6, 6, false, true, false));
    assert!(minimap_result_current(6, 6, true, true, false));
    assert!(minimap_result_current(6, 6, false, true, true));
}

fn clear_video_minimap(ui: &MainWindow) {
    ui.set_video_minimap_valid(false);
    ui.set_video_minimap_image(slint::Image::default());
}

fn sync_video_view(ui: &MainWindow, renderer: &Rc<RefCell<render::Renderer>>) {
    let (percent, geometry) = {
        let render = renderer.borrow();
        let pass = render.video_pass();
        (pass.viewport_percent(), pass.viewport_geometry())
    };
    ui.set_video_zoom_percent(percent);
    if let Some(geometry) = geometry {
        let rect = geometry.visible;
        ui.set_video_minimap_x(rect.x0);
        ui.set_video_minimap_y(rect.y0);
        ui.set_video_minimap_w(rect.x1 - rect.x0);
        ui.set_video_minimap_h(rect.y1 - rect.y0);
    }
}

fn sync_video_trim(ui: &MainWindow, trim: &video_tools::VideoTrimSelection) {
    let duration = trim.duration_us().unwrap_or(0);
    let (a, b) = trim.range().unwrap_or((0, 0));
    tracing::debug!(target: "video", "video trim state start_us={a} end_us={b} duration_us={duration} grips={} repeat={}", trim.grips_visible(), trim.loop_enabled());
    let ratio = |us: u64| {
        if duration == 0 {
            0.0
        } else {
            (us as f64 / duration as f64) as f32
        }
    };
    let time = |us: u64| format!("{}.{:03}", fmt_time(us), (us / 1000) % 1000);
    ui.set_video_trim_available(duration > 0);
    ui.set_video_trim_visible(trim.grips_visible());
    ui.set_video_trim_active(trim.active());
    ui.set_video_trim_non_full(trim.is_non_full());
    ui.set_video_trim_start(ratio(a));
    ui.set_video_trim_end(ratio(b));
    ui.set_video_trim_start_text(time(a).into());
    ui.set_video_trim_end_text(time(b).into());
    ui.set_video_trim_length_text(time(b.saturating_sub(a)).into());
    ui.set_video_trim_loop(trim.loop_enabled());
    ui.set_video_export_highlight(
        ui.get_has_video() && duration > 0 && (trim.is_non_full() || ui.get_video_edited()),
    );
}

fn seek_video_trim(
    ui: &MainWindow,
    trim: &Rc<RefCell<video_tools::VideoTrimSelection>>,
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    target: u64,
) {
    let result = player.borrow_mut().seek(target);
    if let Err(error) = result {
        trim.borrow_mut().set_loop_enabled(false);
        sync_video_trim(ui, &trim.borrow());
        ui.set_status_text(format!("A/B: {error}").into());
        return;
    }
    {
        let mut render = renderer.borrow_mut();
        render.video_pass_mut().on_seek();
        render.video_pass_mut().on_sub_seek();
    }
    tracing::debug!(target: "video", "video trim seek target_us={target}");
    clear_video_minimap(ui);
    ui.set_subtitle_text(Default::default());
    ui.set_position_sec(target as f32 / 1e6);
    ui.set_position_text(fmt_time(target).into());
    ui.window().request_redraw();
}

fn video_has_export_edits(edits: &VideoEdits) -> bool {
    let mut export_edits = edits.clone();
    export_edits.view = Default::default();
    !export_edits.is_neutral()
}

fn sync_video_edits(
    ui: &MainWindow,
    renderer: &Rc<RefCell<render::Renderer>>,
    history: &Rc<RefCell<video_tools::VideoEditHistory>>,
) {
    let edits = history.borrow().current().clone();
    let render_edits = if ui.get_video_crop_open() {
        video_tools::VideoEdits {
            aspect: video_tools::AspectMode::Auto,
            crop: None,
            view: Default::default(),
            ..edits.clone()
        }
    } else {
        edits.clone()
    };
    let changed_context = {
        let mut render = renderer.borrow_mut();
        let pass = render.video_pass_mut();
        let before = pass.minimap_key();
        pass.set_viewport_suspended(ui.get_video_crop_open());
        pass.set_edits(render_edits);
        match (before, pass.minimap_key()) {
            (Some(old), Some(new)) => !old.same_context(&new),
            (None, None) => false,
            _ => true,
        }
    };
    if changed_context {
        clear_video_minimap(ui);
    }
    let edited = video_has_export_edits(&edits);
    ui.set_video_edited(edited);
    ui.set_video_export_highlight(
        ui.get_has_video()
            && ui.get_video_trim_available()
            && (ui.get_video_trim_non_full() || edited),
    );
    ui.set_video_geo_active(
        edits.quarter_turns != 0
            || edits.flip_h
            || edits.flip_v
            || edits.crop.is_some()
            || edits.aspect != video_tools::AspectMode::Auto,
    );
    let h = history.borrow();
    ui.set_video_can_undo(h.can_undo());
    ui.set_video_can_redo(h.can_redo());
    ui.set_video_quarter_turns(edits.quarter_turns as i32);
    ui.set_video_flip_h(edits.flip_h);
    ui.set_video_flip_v(edits.flip_v);
    ui.set_video_aspect(edits.aspect.index());
    sync_video_view(ui, renderer);
    let (vals, texts) = video_color_models(&edits);
    ui.set_video_color_values(slint::ModelRc::new(slint::VecModel::from(vals)));
    ui.set_video_color_texts(slint::ModelRc::new(slint::VecModel::from(texts)));
    ui.window().request_redraw();
}

/// Отображаемый прямоугольник ПОЛНОГО кадра (без кропа) в логических
/// пикселях окна — геометрия кроп-оверлея. Чистая математика по метаданным
/// сессии и текущим правкам: не зависит от последней отрисовки (актуально
/// сразу при входе в режим кропа, даже на паузе).
fn video_display_rect(
    ui: &MainWindow,
    player: &Rc<RefCell<player::Player>>,
    history: &Rc<RefCell<video_tools::VideoEditHistory>>,
) -> Option<video_tools::Rect> {
    let info = player.borrow().video_session()?.info.clone();
    let edits = history.borrow().current().clone();
    let size = ui.window().size();
    let (win_w, win_h) = (size.width as f32, size.height as f32);
    if win_w <= 0.0 || win_h <= 0.0 {
        return None;
    }
    let q = video_tools::combined_quarters(info.rotation_deg, edits.quarter_turns);
    let sar = if info.sar > 0.0 { info.sar } else { 1.0 };
    let (dx, dy, dw, dh) = video_tools::dest_rect_edits(
        info.width as f32,
        info.height as f32,
        sar,
        q,
        video_tools::AspectMode::Auto,
        win_w,
        win_h,
    );
    let scale = ui.window().scale_factor();
    let scale = if scale > 0.0 { scale } else { 1.0 };
    Some(video_tools::Rect::new(
        dx / scale,
        dy / scale,
        dw / scale,
        dh / scale,
    ))
}

/// Геометрия кроп-оверлея: отображаемый кадр + текущая рамка + размер
/// региона в пикселях исходника (текст панели).
#[allow(clippy::too_many_arguments)]
fn sync_video_crop_ui(
    ui: &MainWindow,
    player: &Rc<RefCell<player::Player>>,
    history: &Rc<RefCell<video_tools::VideoEditHistory>>,
    editing: &Rc<RefCell<Option<video_tools::CropRect>>>,
) {
    let Some(disp) = video_display_rect(ui, player, history) else {
        return;
    };
    let crop = *editing.borrow();
    let rect = crop.map_or(disp, |c| video_tools::crop_to_rect(c, disp));
    ui.set_video_crop_img_x(disp.x);
    ui.set_video_crop_img_y(disp.y);
    ui.set_video_crop_img_w(disp.w);
    ui.set_video_crop_img_h(disp.h);
    ui.set_video_crop_rect_x(rect.x);
    ui.set_video_crop_rect_y(rect.y);
    ui.set_video_crop_rect_w(rect.w);
    ui.set_video_crop_rect_h(rect.h);
    // Размер отображаемого региона в пикселях исходного кадра.
    let (vw, vh, deg) = player
        .borrow()
        .video_session()
        .map_or((0u32, 0u32, 0.0f64), |s| {
            (s.info.width, s.info.height, s.info.rotation_deg)
        });
    let edits = history.borrow().current().clone();
    let q = video_tools::combined_quarters(deg, edits.quarter_turns);
    let (cw, ch) = crop.map_or((vw as f32, vh as f32), |c| {
        let fr = video_tools::crop_to_frame(c, q, edits.flip_h, edits.flip_v, vw, vh);
        (fr.width(), fr.height())
    });
    ui.set_video_crop_size_text(format!("{} × {} px", cw.round() as u32, ch.round() as u32).into());
}

/// Заполнить модели дорожек панели настроек и синхронизировать значения
/// пресетов из глобальных настроек.
fn refresh_settings_panel(ui: &MainWindow, prefs: &VideoPrefs) {
    let g = settings::global();
    // Аудио: «По умолчанию» + список дорожек.
    let mut audio: Vec<SharedString> = vec!["По умолчанию".into(), "Без звука".into()];
    audio.extend(
        prefs
            .audio_streams
            .iter()
            .map(|s| prefs.audio_label(s).into()),
    );
    ui.set_audio_tracks(slint::ModelRc::new(slint::VecModel::from(audio)));
    ui.set_audio_track_index(prefs.audio_row());

    // Субтитры: «Авто», «Отключены», дорожки контейнера, внешний файл.
    let mut subs: Vec<SharedString> = vec!["Авто".into(), "Отключены".into()];
    subs.extend(prefs.sub_streams.iter().map(|s| {
        let mut label = prefs.audio_label(s);
        if label.is_empty() {
            label = format!("Дорожка {}", s.index);
        }
        label.into()
    }));
    subs.extend(
        prefs
            .external_names
            .iter()
            .map(|name| SharedString::from(format!("Внешние · {name}"))),
    );
    ui.set_sub_tracks(slint::ModelRc::new(slint::VecModel::from(subs)));
    let sub_index: i32 = match prefs.sub {
        SubSelection::Auto => 0,
        SubSelection::Off => 1,
        SubSelection::Container(idx) => prefs
            .sub_streams
            .iter()
            .position(|s| s.index == idx)
            .map_or(0, |p| p as i32 + 2),
        SubSelection::External(ref name) => prefs
            .external_names
            .iter()
            .position(|n| n == name)
            .map_or(0, |i| (2 + prefs.sub_streams.len() + i) as i32),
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
fn sync_filmstrip(ui: &MainWindow, playlist: &Rc<RefCell<router::Playlist>>, thumbs: &ThumbCache) {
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
            thumb: thumbs
                .get(&m.path)
                .map(|t| t.image.clone())
                .unwrap_or_default(),
            current: i == pl.position(),
        })
        .collect();
    ui.set_filmstrip_items(slint::ModelRc::new(slint::VecModel::from(items)));
    ui.set_filmstrip_current(pl.position() as i32);
}

/// Кэш метаданных панели «Треки» (теги/длительность/мини-обложки).
type TrackMetaCacheRef = Rc<RefCell<audio::tracklist::TrackMetaCache>>;

/// Пересобрать модель панели «Треки» из плейлиста (только аудиофайлы).
/// Мгновенно и дёшево: имена файлов из уже собранного Playlist + готовые
/// метаданные из кэша (теги/длительность/обложки догружаются фоном и
/// подмешиваются последующими пересборками). Никакого чтения диска.
fn sync_audio_list(
    ui: &MainWindow,
    playlist: &Rc<RefCell<router::Playlist>>,
    metas: &TrackMetaCacheRef,
) {
    let pl = playlist.borrow();
    let metas = metas.borrow();
    let mut rows: Vec<TrackRow> = Vec::new();
    let mut current = 0usize;
    for (i, m) in pl.items().iter().enumerate() {
        if m.kind != router::MediaKind::Audio {
            continue;
        }
        if i == pl.position() {
            current = rows.len();
        }
        let name = m
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        let meta = metas.get(&m.path);
        let thumb = meta.filter(|x| x.cover_rgba.is_some()).map(|x| {
            let rgba = x.cover_rgba.as_ref().expect("проверено выше");
            slint::Image::from_rgba8(
                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    rgba, x.cover_w, x.cover_h,
                ),
            )
        });
        let (thumb, has_thumb) = match thumb {
            Some(img) => (img, true),
            None => (slint::Image::default(), false),
        };
        rows.push(TrackRow {
            queue_index: i as i32,
            path: m.path.display().to_string().into(),
            name: name.into(),
            title: meta.map_or(String::new(), |x| x.title.clone()).into(),
            artist: meta.map_or(String::new(), |x| x.artist.clone()).into(),
            duration: meta
                .and_then(|x| x.duration_us)
                .map(fmt_time)
                .unwrap_or_default()
                .into(),
            thumb,
            has_thumb,
        });
    }
    ui.set_audio_list_items(slint::ModelRc::new(slint::VecModel::from(rows)));
    ui.set_audio_list_current(current as i32);
}

/// Заявки на чтение метаданных панели «Треки»: окно вокруг текущего
/// аудиофайла (лениво, ближние — первыми), только аудио. Уже кэшированные
/// и «в полёте» пропускаются. Возвращает число НОВЫХ запросов — вызывающий
/// взводит aux-таймер. Чтение выполняет фоновый воркер (UI-поток диска не
/// касается; FFmpeg не вызывается — lofty + zune-image).
fn request_track_meta(
    playlist: &Rc<RefCell<router::Playlist>>,
    metas: &TrackMetaCacheRef,
    in_flight: &Rc<RefCell<HashSet<PathBuf>>>,
    pending: &Rc<Cell<usize>>,
    jobs_tx: &crossbeam_channel::Sender<PathBuf>,
) -> usize {
    let pl = playlist.borrow();
    let metas = metas.borrow();
    let audio: Vec<&PathBuf> = pl
        .items()
        .iter()
        .filter(|m| m.kind == router::MediaKind::Audio)
        .map(|m| &m.path)
        .collect();
    let n = audio.len();
    if n == 0 {
        return 0;
    }
    // Порядок обхода: текущий, затем чередуем ±d (ленивое окно вокруг
    // текущего индекса; дальние треки — в последнюю очередь).
    let cur = pl
        .current()
        .filter(|m| m.kind == router::MediaKind::Audio)
        .map(|_| {
            pl.items()[..pl.position()]
                .iter()
                .filter(|m| m.kind == router::MediaKind::Audio)
                .count()
        })
        .unwrap_or(0);
    let mut order: Vec<usize> = Vec::with_capacity(49);
    order.push(cur);
    for d in 1..n.min(25) {
        if let Some(i) = cur.checked_add(d).filter(|i| *i < n) {
            order.push(i);
        }
        if cur >= d {
            order.push(cur - d);
        }
    }
    let mut requested = 0usize;
    for i in order {
        let path = audio[i].clone();
        if metas.get(&path).is_some() {
            continue; // уже в кэше
        }
        if !in_flight.borrow_mut().insert(path.clone()) {
            continue; // чтение уже идёт
        }
        if let Err(err) = jobs_tx.try_send(path) {
            in_flight.borrow_mut().remove(&err.into_inner());
            break;
        }
        requested += 1;
    }
    pending.set(pending.get() + requested);
    if requested > 0 {
        tracing::debug!(target: "audio", requested, cur, total = n, "панель «Треки»: заявки на метаданные");
    }
    requested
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
    let hi = pos.saturating_add(41).min(pl.len());
    let mut requested = 0usize;
    for i in lo..hi {
        let m = &pl.items()[i];
        if m.kind != router::MediaKind::Image
            || archive::is_archive_path(&m.path)
            || thumbs.contains_key(&m.path)
        {
            continue;
        }
        if !in_flight.borrow_mut().insert(m.path.clone()) {
            continue; // декод уже идёт
        }
        if jobs_tx.try_send(m.path.clone()).is_ok() {
            requested += 1;
        } else {
            in_flight.borrow_mut().remove(&m.path);
            break;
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
    const RADIUS: usize = 2;
    let paths = playlist.borrow().image_window(&cur, RADIUS);
    // Новое поколение: задачи прошлых переключений перестают быть нужными при смене фото.
    cache.prepare_for_target(&cur);
    let neighbors = cache.missing_neighbors(&paths, &cur, RADIUS);
    if !neighbors.is_empty() {
        tracing::debug!(target: "app", count = neighbors.len(), current = %cur.display(), "предзагрузка: задачи соседей (+1, +2, -1, -2)");
    }
    for p in neighbors {
        if !cache.mark_in_flight(&p) {
            continue;
        }
        let cache = Arc::clone(cache);
        let stamp = cache
            .generation()
            .load(std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            match crate::render::image_pass::decode_image_proxy(&p) {
                Ok(img) => {
                    // put отбрасывает результат устаревшей генерации.
                    cache.put(img, stamp);
                }
                Err(err) => {
                    cache.finish_failed(&p);
                    tracing::warn!(target: "app", path = %p.display(), error = %err, "предзагрузка не удалась");
                }
            }
        });
    }
}

/// Замер VmRSS текущего процесса из /proc/self/status.
fn log_vm_rss(tag: &str) {
    if cfg!(target_os = "linux")
        && tracing::enabled!(tracing::Level::DEBUG)
        && let Ok(status) = std::fs::read_to_string("/proc/self/status")
    {
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                tracing::info!(target: "app", "[RAM] {tag}: {line}");
                eprintln!("[RAM] {tag}: {line}");
                break;
            }
        }
    }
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
fn apply_bg_custom(ui: &MainWindow, editor: &Rc<RefCell<image_editor::ImageEditor>>, hex: &str) {
    let Some((r, g, b)) = image_editor::parse_hex_color(hex) else {
        return;
    };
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
static DIAG_KEEP_UI: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("KOMA_DIAG").as_deref() == Ok("keep-ui"));

/// Взвести SingleShot-таймер автоскрытия HUD (2.5 с без движения мыши).
/// Если курсор стоит над панелью управления - скрытие откладывается
/// (перевзводим таймер).
fn arm_hud_hide(timer: &Rc<slint::Timer>, weak: &slint::Weak<MainWindow>) {
    let cb_timer = Rc::clone(timer);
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
                || ui.get_video_crop_open()
                || ui.get_video_color_open()
                || ui.get_video_geo_open()
                || ui.get_video_speed_open()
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

fn attach_video(
    ui: &MainWindow,
    p: &player::Player,
    renderer: &RefCell<render::Renderer>,
    video_prefs: &RefCell<VideoPrefs>,
    path: &Path,
    info: &media::video_dec::VideoInfo,
) {
    {
        if let Some(session) = p.video_session() {
            // The pointer can stay still across a source or track change.
            ui.invoke_timeline_preview(ui.get_preview_target());
            let (audio, subtitles) = session.delays_ms();
            ui.set_audio_delay_ms(audio);
            ui.set_subtitle_delay_ms(subtitles);
            let clock = p.clock().expect("аудиовыход создан play_video").clone();
            renderer
                .borrow_mut()
                .video_pass_mut()
                .set_source(render::video_pass::VideoSource {
                    frame_rx: session.frame_rx.clone(),
                    subtitle_delay_ms: Arc::clone(&session.subtitle_delay_ms),
                    serial: Arc::clone(&session.serial),
                    clock,
                    // ВАЖНО: по наличию аудиопотока в контейнере (audio_decoder уже
                    // забран take() в play_video: проверка по нему давала
                    // false, VideoPass вёл часы сам поверх аудио-часов -
                    // видео шло вдвое быстрее).
                    has_audio_stream: info.has_audio,
                    info: info.clone(),
                    ended: Arc::clone(&session.eof),
                    path: path.to_owned(),
                });
            let external = session.external_sub.as_ref();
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
            prefs.sub_streams = session
                .streams
                .subs
                .iter()
                .filter(|s| media::video_dec::supported_subtitle(&s.codec))
                .cloned()
                .collect();
            prefs.external_names = info.external_names.clone();
        }
    }
    refresh_settings_panel(ui, &video_prefs.borrow());
}

// Only one native open may be in flight. A newer request replaces the
// pending one. Arc identity remains stable across seeks, even on the same path.
struct TrackChange {
    source: Arc<std::sync::atomic::AtomicU64>,
    prefs: VideoPrefs,
}

// A failed Video -> Video transition never enters another renderer mode.
// Drop the retained frame and session together before another command can run.
fn fail_video(
    player: &RefCell<player::Player>,
    renderer: &RefCell<render::Renderer>,
    ui: &MainWindow,
    error: impl std::fmt::Display,
) {
    player.borrow_mut().stop();
    renderer
        .borrow_mut()
        .set_media_mode(render::ActiveMediaMode::Empty);
    ui.set_media_mode(0);
    ui.set_has_video(false);
    sync_video_trim(ui, &video_tools::VideoTrimSelection::default());
    ui.set_has_audio(false);
    ui.set_playing(false);
    ui.set_subtitle_text(Default::default());
    ui.set_track_title(Default::default());
    ui.set_file_title(Default::default());
    ui.set_position_sec(0.0);
    ui.set_position_text("0:00".into());
    ui.set_duration_sec(0.0);
    ui.set_duration_text("0:00".into());
    ui.set_video_zoom_open(false);
    ui.set_video_crop_open(false);
    ui.set_video_speed_open(false);
    ui.set_video_geo_open(false);
    ui.set_video_color_open(false);
    ui.set_video_compare_active(false);
    ui.set_info_open(false);
    ui.set_status_text(format!("Видео: {error}").into());
    ui.window().request_redraw();
}

fn report_video_error(
    player: &RefCell<player::Player>,
    renderer: &RefCell<render::Renderer>,
    ui: &MainWindow,
) -> bool {
    let error = player
        .borrow()
        .video_session()
        .and_then(|session| session.take_error());
    if let Some(error) = error {
        fail_video(player, renderer, ui, error);
        true
    } else {
        false
    }
}

#[test]
fn timeline_selection_hides_without_erasing_and_resets_only_at_source_boundary() {
    let mut trim = video_tools::VideoTrimSelection::default();
    trim.reset_for_source(Some(1_000_001));
    trim.reveal_grips();
    trim.set_start_us(200_001);
    trim.set_end_us(900_001);
    trim.set_loop_enabled(true);
    trim.toggle_grips();
    assert_eq!(trim.range(), Some((200_001, 900_001)));
    assert!(trim.active());
    assert!(trim.loop_enabled());
    assert_eq!(trim.loop_target(900_000), None);
    assert_eq!(trim.loop_target(900_001), Some(200_001));
    trim.reset_for_source(Some(2_000_000));
    assert_eq!(trim.range(), Some((0, 2_000_000)));
    assert!(!trim.active());
    assert!(!trim.loop_enabled());
}
/// Один тик таймера видео (Repeating, 8 мс): субтитры, петля A <-> B,
/// HUD-таймлайн (~30 Гц) и запрос перерисовки, когда кадр «на время»
/// ([`render::video_pass::VideoPass::redraw_delay`]).
///
/// Тик не владеет планированием (без перевзвода цепочки): нестабильность
/// SingleShot-цепочки давала дыры в BeforeRendering до 0.5-0.7 с. На
/// паузе/конце `redraw_delay` возвращает `None` - redraw не запрашивается,
/// а таймер останавливается (энергосбережение; шаг видео держит его сам).
fn effective_repeat(saved: router::RepeatMode, trim_active: bool) -> router::RepeatMode {
    if trim_active {
        router::RepeatMode::Off
    } else {
        saved
    }
}

fn accept_gapless_route(
    queue: &mut router::Playlist,
    snapshot: Option<(u64, router::GaplessNext)>,
    token: u64,
    path: &Path,
) -> bool {
    snapshot.is_some_and(|(expected, next)| {
        expected == token && next.file.path == path && queue.commit_gapless(&next).is_some()
    })
}

#[test]
fn gapless_commit_requires_token_path_and_exact_queue_occurrence() {
    use router::{MediaFile, MediaKind, Playlist};
    let files = ["a.wav", "a.wav", "b.flac"].map(|p| MediaFile {
        path: PathBuf::from(p),
        kind: MediaKind::Audio,
    });
    let mut list = Playlist::selected(files.to_vec(), 0);
    let next = list.peek_gapless_next().unwrap();
    assert!(!accept_gapless_route(
        &mut list,
        Some((1, next.clone())),
        2,
        Path::new("a.wav")
    ));
    assert!(!accept_gapless_route(
        &mut list,
        Some((1, next.clone())),
        1,
        Path::new("b.flac")
    ));
    assert_eq!(list.position(), 0);
    assert!(accept_gapless_route(
        &mut list,
        Some((1, next.clone())),
        1,
        Path::new("a.wav")
    ));
    assert_eq!(list.position(), 1);
    assert!(!accept_gapless_route(
        &mut list,
        Some((1, next)),
        1,
        Path::new("a.wav")
    ));
    let next = list.peek_gapless_next().unwrap();
    list.set_shuffle(true);
    assert!(!accept_gapless_route(
        &mut list,
        Some((2, next)),
        2,
        Path::new("b.flac")
    ));
    assert_eq!(list.position(), 1);
}

fn next_after_eof(playlist: &mut router::Playlist, trim_active: bool) -> Option<router::MediaFile> {
    let saved = playlist.repeat_mode();
    playlist.set_repeat_mode(effective_repeat(saved, trim_active));
    let next = playlist.on_track_ended().cloned();
    // Only the single synchronous EOF decision uses the effective setting:
    // keep the preference and navigation state for subsequent ordinary playback.
    playlist.set_repeat_mode(saved);
    next
}

#[test]
fn trim_repeat_off_never_wraps_or_restarts_but_preserves_saved_mode() {
    use router::{MediaFile, MediaKind, Playlist, RepeatMode};
    let files = vec![
        MediaFile {
            path: PathBuf::from("a.mp4"),
            kind: MediaKind::Video,
        },
        MediaFile {
            path: PathBuf::from("b.mp4"),
            kind: MediaKind::Video,
        },
    ];
    for saved in [RepeatMode::Track, RepeatMode::All] {
        let mut list = Playlist::selected(files.clone(), 0);
        list.set_repeat_mode(saved);
        assert_eq!(
            next_after_eof(&mut list, true).unwrap().path,
            Path::new("b.mp4")
        );
        assert!(next_after_eof(&mut list, true).is_none());
        assert_eq!(list.repeat_mode(), saved);
        assert_eq!(effective_repeat(saved, false), saved);
    }
}

fn video_tick(
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    weak: &slint::Weak<MainWindow>,
    hud_last: &Rc<Cell<Option<Instant>>>,
    trim: &Rc<RefCell<video_tools::VideoTrimSelection>>,
    timer: &Rc<slint::Timer>,
) {
    let Some(ui) = weak.upgrade() else { return };
    if report_video_error(player, renderer, &ui) {
        trim.borrow_mut().reset_for_source(None);
        sync_video_trim(&ui, &trim.borrow());
        timer.stop();
        return;
    }
    // Re-evaluate here, not in start_video_timer: its callers may hold a
    // mutable Player or Renderer borrow. Change only when the cadence changes.
    let interval = {
        let player = player.borrow();
        player
            .video_session()
            .map_or(render::video_pass::VIDEO_TICK, |session| {
                render::video_pass::video_poll_interval(
                    session.info.fps,
                    player.speed(),
                    ui.get_playing(),
                )
            })
    };
    if timer.interval() != interval {
        timer.set_interval(interval);
    }
    // Чистый текст субтитров (Plain Text) - опрос в UI.
    let text = renderer
        .borrow()
        .video_pass()
        .subtitle_text()
        .unwrap_or_default();
    if ui.get_subtitle_text() != text {
        ui.set_subtitle_text(text.into());
    }
    // Петля A <-> B на видео: достижение B -> перемотка на A (сброс
    // Instant-часов и трека субтитров — как обычный seek). Аудио следует
    // за тем же seek'ом (единый demux-поток), кольцо осушается.
    let pos = player.borrow().position_us().unwrap_or_default();
    let target = trim.borrow().loop_target(pos);
    if ui.get_has_video()
        && ui.get_playing()
        && let Some(target) = target
    {
        seek_video_trim(&ui, trim, renderer, player, target);
    }
    // HUD-таймлайн при активном видео: ~30 Гц (аудио-poll даёт лишь ~12 Гц -
    // бегунок прогресса прыгал рывками).
    if ui.get_hud_visible() && ui.get_playing() {
        let now = Instant::now();
        let due = hud_last
            .get()
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(33));
        if due && let Some(us) = player.borrow().position_us() {
            ui.set_position_sec(us as f32 / 1.0e6);
            ui.set_position_text(fmt_time(us).into());
            hud_last.set(Some(now));
        }
    }
    // Перерисовка под момент показа следующего кадра: ZERO - кадр «на время»
    // или гейт старта; положительная - ждём (следующий тик проверит снова).
    let delay = renderer.borrow_mut().video_pass_mut().redraw_delay();
    if ui.get_video_stats_visible() {
        ui.invoke_video_stats_refresh(delay.is_none() && !ui.get_playing());
    }
    match delay {
        Some(d) if d.is_zero() => {
            // Slint 1.18 on Windows adds a refresh-period timer. Playback
            // already has a deadline. Enqueue only due frames directly,
            // keeping Slint's normal draw path and swap interval.
            #[cfg(windows)]
            if ui
                .window()
                .with_winit_window(|w| w.request_redraw())
                .is_some()
            {
                return;
            }
            ui.window().request_redraw();
        }
        None if !ui.get_playing() => {
            if let Some(pts) = renderer.borrow().video_pass().step_resume_pts() {
                ui.set_position_sec(pts as f32 / 1.0e6);
                ui.set_position_text(fmt_time(pts).into());
            }
            // Пауза/конец и шаг не активен: таймер больше не нужен
            // (0% CPU на паузе — инвариант энергосбережения).
            timer.stop();
        }
        _ => {}
    }
}

#[derive(Clone)]
enum LeaveImage {
    Open(PathBuf, router::MediaKind),
    Step(isize),
    TiffPage(i32),
    Track(isize),
    Pick(usize, PathBuf),
    Queue(Rc<router::Playlist>),
    Delete,
    Close,
    #[cfg(windows)]
    Restart,
}

impl LeaveImage {
    // Keep the event loop draining progress until the coordinator reports
    // Finished after joining its writers, including on cancellation.
    fn waits_for_batch(&self, running: bool) -> bool {
        running && self.closes()
    }

    fn closes(&self) -> bool {
        match self {
            Self::Close => true,
            #[cfg(windows)]
            Self::Restart => true,
            _ => false,
        }
    }
}

fn decode_poll_needed(current: u64, pending: Option<u64>, tiff_pending: bool) -> bool {
    pending == Some(current) || tiff_pending
}

fn upgrade_is_current(request: u64, current: u64, tiff_pending: bool) -> bool {
    request == current && !tiff_pending
}

#[test]
fn explicit_page_outlives_empty_generic_decode_slot_and_blocks_stale_upgrades() {
    assert!(decode_poll_needed(7, None, true));
    assert!(!decode_poll_needed(7, Some(6), false));
    assert!(decode_poll_needed(7, Some(7), false));
    assert!(!upgrade_is_current(6, 7, false));
    assert!(!upgrade_is_current(7, 7, true));
    assert!(upgrade_is_current(7, 7, false));
}

// Ordinary cursor movement restores the exact prior occurrence on image failure.
// A replacement queue may be restored only if no subsequent live edits changed it.
fn restore_image_queue(
    queue: &mut router::Playlist,
    mut before: router::Playlist,
    replaced: Option<&[router::MediaFile]>,
) -> bool {
    if queue.items() != replaced.unwrap_or(before.items()) {
        return false;
    }
    if replaced.is_none() {
        return queue.jump_index(before.position());
    }
    before.set_repeat_mode(queue.repeat_mode());
    before.set_shuffle(queue.is_shuffle());
    *queue = before;
    true
}

type QueueRollback = Rc<RefCell<Option<(router::Playlist, Option<Vec<router::MediaFile>>)>>>;

fn rollback_failed_open(
    ui: &MainWindow,
    queue: &Rc<RefCell<router::Playlist>>,
    rollback: &QueueRollback,
    scan_id: &Cell<u64>,
    scan_pending: &Cell<bool>,
) {
    if let Some((before, replaced)) = rollback.borrow_mut().take() {
        if restore_image_queue(&mut queue.borrow_mut(), before, replaced.as_deref()) {
            scan_id.set(scan_id.get().wrapping_add(1));
            scan_pending.set(false);
        }
        ui.global::<Collection>().invoke_project(0, false);
    }
}

fn document_pager(
    img: &render::image_pass::DecodedImage,
) -> Option<render::image_pass::DocumentPage> {
    img.document_page()
        .filter(|p| img.is_archive() || p.count > 1)
}

fn project_document_pager(ui: &MainWindow, img: Option<&render::image_pass::DecodedImage>) {
    let page = img.and_then(document_pager);
    ui.set_tiff_page_index(page.map_or(0, |p| p.index as i32));
    ui.set_tiff_page_count(page.map_or(0, |p| p.count as i32));
    ui.set_archive_page(img.is_some_and(|img| img.is_archive()));
    ui.set_archive_page_name(
        img.and_then(|img| img.meta.archive_page.as_ref())
            .map_or_else(Default::default, |page| page.name.as_str().into()),
    );
}

fn tiff_step(index: u32, count: u32, step: i32) -> Option<u32> {
    if count <= 1 || !matches!(step, -1 | 1) {
        return None;
    }
    index.checked_add_signed(step).filter(|&next| next < count)
}

#[test]
fn failed_mixed_image_restores_exact_duplicate_occurrence_not_path_lookup() {
    use router::{MediaFile, MediaKind, Playlist};
    let image = MediaFile {
        path: "duplicate.png".into(),
        kind: MediaKind::Image,
    };
    let broken = MediaFile {
        path: "broken.cbz".into(),
        kind: MediaKind::Image,
    };
    let movie = MediaFile {
        path: "movie.mp4".into(),
        kind: MediaKind::Video,
    };
    let before = Playlist::selected(vec![image.clone(), movie.clone(), image, broken], 2);
    let mut queue = before.clone();
    queue.next();
    assert!(restore_image_queue(&mut queue, before.clone(), None));
    assert_eq!(queue.position(), 2);
    queue.append(vec![movie]);
    assert!(!restore_image_queue(&mut queue, before, None));
    assert_eq!(queue.len(), 5);
}

#[test]
fn archive_pager_is_visible_even_for_a_single_page() {
    use render::image_pass::{DecodedImage, TiffPage};
    let mut image = DecodedImage::default();
    assert!(document_pager(&image).is_none());
    image.meta.tiff_page = Some(TiffPage { index: 0, count: 1 });
    assert!(document_pager(&image).is_none());
    image.meta.archive_page = Some(archive::ArchivePage {
        index: 0,
        count: 1,
        ordinal: 3,
        name: "chapter/001.png".into(),
        crc32: 0,
        compressed_size: 1,
        uncompressed_size: 1,
    });
    assert_eq!(document_pager(&image).unwrap().count, 1);
    image.meta.archive_page = None;
    image.meta.tiff_page = Some(TiffPage { index: 1, count: 2 });
    assert_eq!(document_pager(&image).unwrap().index, 1);
}

#[test]
fn tiff_navigation_cannot_wrap_or_skip() {
    assert_eq!(tiff_step(0, 3, -1), None);
    assert_eq!(tiff_step(0, 3, 1), Some(1));
    assert_eq!(tiff_step(2, 3, -1), Some(1));
    assert_eq!(tiff_step(2, 3, 1), None);
    assert_eq!(tiff_step(0, 3, 2), None);
    assert_eq!(tiff_step(0, 1, 1), None);
}

#[test]
fn batch_holds_close_but_allows_navigation_until_finished() {
    assert!(LeaveImage::Close.waits_for_batch(true));
    assert!(!LeaveImage::Step(1).waits_for_batch(true));
    assert!(!LeaveImage::Close.waits_for_batch(false));
}

fn main() -> anyhow::Result<()> {
    // Условный ноль времени старта: первая строка main(). Далее все фазы
    // старта фиксируются лёгкими метками prof::mark (breakdown печатается
    // после первого завершённого кадра - см. Renderer::notify).
    prof::init();
    let early = Rc::new(RefCell::new(None));
    let result = run(Rc::clone(&early));
    // Keep ownership even when window or renderer setup fails before
    // the CLI session is adopted by the player.
    media::video_dec::finish_workers(early.take())?;
    result
}

fn audio_summary(ui: &MainWindow, player: &player::Player) {
    ui.global::<Options>().set_audio_summary(
        format!(
            "Громкость {:.0}% · Скорость {:.2}× · Эквалайзер {}",
            player.volume() * 100.0,
            player.speed(),
            if player.is_eq_enabled() {
                "вкл."
            } else {
                "выкл."
            }
        )
        .into(),
    );
}

fn restore_audio(
    ui: &MainWindow,
    profile: &profile::Profile,
    player: &RefCell<player::Player>,
    playlist: &RefCell<router::Playlist>,
) {
    let prefs = profile.read();
    player
        .borrow_mut()
        .configure_output(prefs.output.clone(), prefs.volume);
    ui.set_volume(prefs.volume);
    set_speed(ui, &player.borrow(), prefs.speed);
    equalizer::restore(ui, profile, &player.borrow());
    let mut list = playlist.borrow_mut();
    list.set_repeat_mode(match prefs.repeat {
        1 => router::RepeatMode::Track,
        2 => router::RepeatMode::All,
        _ => router::RepeatMode::Off,
    });
    list.set_shuffle(prefs.shuffle);
    ui.set_audio_repeat_mode(prefs.repeat.into());
    ui.set_audio_shuffle(prefs.shuffle);
}

fn set_speed(ui: &MainWindow, player: &player::Player, requested: f32) {
    player.set_speed(requested.clamp(video_tools::SPEED_MIN, video_tools::SPEED_MAX));
    let speed = player.speed();
    let text = SharedString::from(format!("{speed:.2}x"));
    ui.set_audio_speed(speed);
    ui.set_video_speed(speed);
    ui.set_audio_speed_text(text.clone());
    ui.set_video_speed_text(text);
}

fn run(early_video: Rc<RefCell<Option<media::video_dec::VideoOpen>>>) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    prof::mark("main: трассировка инициализирована");
    let load_start = Instant::now();
    let (prefs_file, mut prefs, mut prefs_warning) =
        storage::Store::<preferences::Preferences>::load(false);
    #[cfg(windows)]
    let prefs_file = {
        let mut file = prefs_file;
        file.first_install(&mut prefs, env!("CARGO_PKG_VERSION_PRE"), || {
            std::env::current_exe()
                .is_ok_and(|exe| exe.with_file_name(".koma-install.json").is_file())
        });
        file
    };
    prefs.validate();
    if shortcuts::sanitize(&mut prefs.shortcuts) {
        prefs_warning = Some("Проверьте сочетания клавиш. Конфликты сброшены.".into());
    }
    tracing::info!(target:"app", load_us = load_start.elapsed().as_micros() as u64, "preferences loaded");
    prefs.apply_video();

    // ---- Ранний декод CLI-изображения (t = 0) и 1-слотовый mailbox декодера ----
    // Канал декодирования создаётся до окна: если в CLI передано изображение,
    // zune-image декодирует его ПАРАЛЛЕЛЬНО созданию окна и OpenGL-контекста
    // (результат уходит в общий канал, UI заберёт его первым poll-тиком).
    let image_generation = Arc::new(AtomicU64::new(0));
    let (decode_tx, decode_rx) = crossbeam_channel::bounded::<(u64, DecodeResult)>(4);
    let cli_paths: Vec<_> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let cli_arg = cli_paths.first().cloned();
    if let Some(path) = &cli_arg {
        router::media_path_text(path)?;
    }
    let cli_kind = cli_arg.as_deref().and_then(router::classify);
    let early_decode = cli_kind == Some(router::MediaKind::Image);
    prof::mark("main: CLI classified");
    // On Windows a concurrent D3D11 device open can stall GL window
    // creation even after the decoder has timed out to software. Let Slint
    // finish creating its window before entering the hardware driver.
    let open_video = || {
        let path = cli_arg.as_ref()?.clone();
        let opts = VideoPrefs::default().to_options();
        Some(std::thread::spawn(move || {
            media::video_dec::VideoSession::open(&path, 48_000, opts)
        }))
    };
    let video_cli = cli_kind == Some(router::MediaKind::Video);
    let mut initial_renderer = render::Renderer::new();
    if video_cli {
        initial_renderer.prepare_video();
    }
    let defer_device = video_cli && cfg!(windows) && settings::global().hwaccel();
    if video_cli && !defer_device {
        early_video.replace(open_video());
    }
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
    let image_mailbox = image_mailbox::ImageMailbox::start(
        Arc::clone(&image_generation),
        Arc::clone(&last_shown_gen),
        decode_tx.clone(),
    );

    prof::mark("ui: begin Slint window");
    let ui = MainWindow::new()?;
    ui.on_media_basename(|title| {
        std::path::Path::new(title.as_str())
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .into()
    });
    ui.global::<Options>().set_windows(cfg!(windows));
    ui.global::<Options>()
        .set_current_version(env!("CARGO_PKG_VERSION").into());
    log_vm_rss("пустое окно");
    prof::mark("ui: окно Slint создано");
    if defer_device {
        early_video.replace(open_video());
    }

    ui.global::<Design>().set_zoom_index(prefs.ui_scale.into());
    ui.set_frameless(prefs.frameless);
    ui.set_overlay_hud(prefs.overlay);
    let profile = profile::Profile::new(&ui, prefs, prefs_file);
    input::install(&ui, &profile);
    let save_profile = profile.clone();
    ui.global::<Options>().on_save(move || save_profile.save());
    let overlay_profile = profile.clone();
    ui.on_overlay_changed(move |overlay| overlay_profile.change(|p| p.overlay = overlay));
    if let Some(message) = prefs_warning {
        ui.global::<Options>().set_notice(message.clone().into());
        ui.set_status_text(message.into());
    }
    if cli_kind == Some(router::MediaKind::Audio) && tracing::enabled!(tracing::Level::DEBUG) {
        std::thread::spawn(
            || tracing::debug!(device = ?audio::output::AudioOutput::default_device_name(), "default output"),
        );
    }

    // ---- Рендер-пайплайн (libplacebo underlay) ----
    let renderer = Rc::new(RefCell::new(initial_renderer));
    // Слабая ссылка на окно: геометрия стеклянных панелей + индикатор масштаба.
    renderer.borrow_mut().set_ui(ui.as_weak());
    // Редактор изображений: undo/воркеры/оркестрация (см. image_editor.rs).
    let fs_busy = Rc::new(Cell::new(false));
    let editor =
        image_editor::ImageEditor::new(Rc::clone(&renderer), ui.as_weak(), Rc::clone(&fs_busy));
    animation::install(
        &ui,
        renderer.clone(),
        editor.clone(),
        image_generation.clone(),
    );
    // Плейлист объявлен до poll-цикла: готовые сканы из фонового потока
    // применяются в poll/audio_poll (см. spawn_playlist_scan).
    let initial_queue = if cli_paths.len() > 1 {
        collection::selection(cli_paths, 0, cli_kind).unwrap_or_default()
    } else {
        router::Playlist::default()
    };
    let playlist = Rc::new(RefCell::new(initial_queue));
    let nav_profile: Rc<RefCell<Option<NavProfile>>> = Rc::new(RefCell::new(None));
    ui.window().set_rendering_notifier({
        let renderer = Rc::clone(&renderer);
        let nav_prof = Rc::clone(&nav_profile);
        let window = ui.as_weak();
        move |state, api| {
            if matches!(state, slint::RenderingState::BeforeRendering)
                && let Some(ui) = window.upgrade()
                && ui.get_has_video()
            {
                renderer.borrow_mut().video_pass_mut().caption_limit = ui.get_caption_limit();
            }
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
    let decode_pending = Rc::new(Cell::new(None::<u64>));
    let poll_timer = Rc::new(slint::Timer::default());

    // ---- Плеер (объявлен до poll-цикла - там снимок для панели «ⓘ») ----
    let player = Rc::new(RefCell::new(player::Player::new()));
    let gapless_fence: LateFnSlot = Rc::new(RefCell::new(None));
    let gapless_session = Rc::new(Cell::new(0_u64));
    restore_audio(&ui, &profile, &player, &playlist);
    // Текущий медиафайл + характеристики аудио: источники панели
    // «Характеристики медиа» (клавиша I / ⓘ).
    let current_media: CurrentMedia = Rc::new(RefCell::new(
        cli_arg
            .as_ref()
            .map(|p| (p.clone(), router::MediaKind::Image)),
    ));
    let preview = preview::Preview::install(&ui, player.clone(), current_media.clone());
    let audio_info: AudioInfoSlot = Rc::new(RefCell::new(None));
    diagnostics::install(&ui, renderer.clone(), player.clone(), audio_info.clone());
    // GPS-геометка изображения (кнопки «Открыть на карте» / «Копировать
    // координаты» панели «ⓘ»).
    let gps_slot: Rc<RefCell<Option<media::exif::GpsCoords>>> = Rc::new(RefCell::new(None));
    // Диагностика KOMA_PANEL=info для CLI-изображения (открывается в poll).
    let diag_info_pending = Rc::new(Cell::new(false));

    // ---- Скан плейлиста в фоновом потоке ----
    // Сканирование родительской папки (read_dir + классификация каждого
    // файла, распознавание заголовка только у открытого файла)
    // выполняется ПОСЛЕ показа первого кадра: `open_path` лишь ставит задачу
    // в поток, готовый плейлист приходит каналом и применяется в poll-циклах.
    // До его прихода действует предыдущий плейлист (Next/Prev могут на
    // мгновение переключить по устаревшему списку - для холодного старта это
    // десятки мс выигрыша на папках с тысячами файлов).
    let (playlist_tx, playlist_rx) = crossbeam_channel::bounded(2);
    let playlist_generation = Rc::new(Cell::new(0_u64));
    let playlist_pending = Rc::new(Cell::new(false));
    let poll_scan_id = Rc::clone(&playlist_generation);
    let removed_tracks = Rc::new(RefCell::new(HashSet::<PathBuf>::new()));
    let spawn_playlist_scan = {
        let queue = playlist.clone();
        let removed = Rc::clone(&removed_tracks);
        let tx = playlist_tx.clone();
        let scan = latest::latest_worker("playlist-scan", move |(id, path): (u64, PathBuf)| {
            let pl = router::Playlist::new_around(&path);
            tracing::info!(target: "app", items = pl.len(), path = %path.display(), "фон. поток: плейлист собран");
            let _ = tx.send((id, pl));
        });
        let generation = Rc::clone(&playlist_generation);
        let pending = Rc::clone(&playlist_pending);
        Rc::new(move |path: PathBuf| {
            if queue.borrow().curated()
                && queue
                    .borrow()
                    .current()
                    .is_some_and(|file| file.path == path)
            {
                return;
            }
            removed
                .borrow_mut()
                .retain(|p| p.parent() == path.parent() && *p != path);
            let id = generation.get().wrapping_add(1);
            generation.set(id);
            pending.set(true);
            scan((id, path));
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
    let (thumb_jobs_tx, thumb_jobs_rx) = crossbeam_channel::bounded::<PathBuf>(96);
    let (thumb_tx, thumb_rx) = crossbeam_channel::bounded::<(PathBuf, Option<gallery::Thumb>)>(64);
    // Панель «Треки» (аудио): кэш метаданных + каналы фонового чтения
    // (единственный воркер: lofty/zune-image, результаты - каналом;
    // FFmpeg не затрагивается).
    let track_metas: TrackMetaCacheRef =
        Rc::new(RefCell::new(audio::tracklist::TrackMetaCache::default()));
    let track_meta_pending = Rc::new(Cell::new(0usize));
    let track_meta_in_flight: Rc<RefCell<HashSet<PathBuf>>> = Rc::new(RefCell::new(HashSet::new()));
    let (track_jobs_tx, track_jobs_rx) = crossbeam_channel::bounded::<PathBuf>(64);
    let (track_res_tx, track_res_rx) =
        crossbeam_channel::bounded::<(PathBuf, Option<audio::tracklist::TrackMeta>)>(64);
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
    let poll_generation = Arc::clone(&image_generation);
    let poll_prefetch = Arc::clone(&prefetch_cache);
    let poll_current_media = Rc::clone(&current_media);

    // Таймер и воркер бесшовного апгрейда экранного прокси (≤2560px) до полного разрешения.
    // Если пользователь задержался на фото ≥150 мс (или приблизил зумом / включил инструмент),
    // в фоне декодируется оригинал и подменяет текстуры без сброса зума/пана/кропа.
    let tiff_pending = Rc::new(RefCell::new(
        None::<(u64, PathBuf, u32, files::FileVersion)>,
    ));
    let (upgrade_tx, upgrade_rx) = crossbeam_channel::bounded(2);
    let (upgrade_jobs, requests) =
        crossbeam_channel::bounded::<(u64, PathBuf, u32, Option<files::FileVersion>)>(1);
    let cancel_upgrade = requests.clone();
    std::thread::spawn(move || {
        while let Ok((id, path, page, version)) = requests.recv() {
            let result = (|| {
                if let Some(version) = version {
                    version.verify(&path)?;
                }
                let image = render::image_pass::decode_image_file_page(&path, page)?;
                if let Some(version) = version {
                    version.verify(&path)?;
                }
                Ok::<_, anyhow::Error>(image)
            })();
            if upgrade_tx.send((id, result)).is_err() {
                break;
            }
        }
    });
    let upgrade_timer = Rc::new(slint::Timer::default());
    let start_poll_slot: LateFnSlot = Rc::new(RefCell::new(None));
    let schedule_upgrade: Rc<dyn Fn(u64)> = {
        let upgrade_timer = Rc::clone(&upgrade_timer);
        let renderer = Rc::clone(&renderer);
        let start_poll_slot = Rc::clone(&start_poll_slot);
        let generation = Arc::clone(&image_generation);
        let tiff_pending = Rc::clone(&tiff_pending);
        Rc::new(move |delay_ms: u64| {
            if tiff_pending.borrow().is_some() {
                return;
            }
            let (path, page, version) = match renderer.borrow().image_pass().active_image() {
                Some(img) if img.is_proxy && img.format != "PREVIEW" => {
                    (PathBuf::from(&img.path), img.page_index(), img.file_version)
                }
                _ => return,
            };
            let id = generation.load(Ordering::Acquire);
            let tx = upgrade_jobs.clone();
            let cancel = cancel_upgrade.clone();
            let start_poll_slot = Rc::clone(&start_poll_slot);
            let generation = Arc::clone(&generation);
            let tiff_pending = Rc::clone(&tiff_pending);
            let do_upgrade = move || {
                if !upgrade_is_current(
                    id,
                    generation.load(Ordering::Acquire),
                    tiff_pending.borrow().is_some(),
                ) {
                    return;
                }
                let _ = cancel.try_recv();
                if tx.try_send((id, path.clone(), page, version)).is_ok()
                    && let Some(sp) = start_poll_slot.borrow().as_ref()
                {
                    sp();
                }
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
    // Keep at most one clean, shared revision until a replacement decodes.
    let previous_image = Rc::new(RefCell::new(None::<render::image_pass::EditSnapshot>));
    let image_queue_rollback: QueueRollback = Rc::default();
    let apply_image = {
        let profile = profile.clone();
        let previous = previous_image.clone();
        let queue_rollback = image_queue_rollback.clone();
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
        Rc::new(
            move |gen_id: u64, img: render::image_pass::DecodedImage, page_navigation: bool| {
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
                previous.borrow_mut().take();
                let is_cover = img.path == "cover-art";
                if !is_cover {
                    queue_rollback.borrow_mut().take();
                }
                let animated = !is_cover && img.meta.animation_delay.is_some();
                let is_proxy = img.is_proxy;

                if !is_cover {
                    project_document_pager(&ui, Some(&img));
                }
                if is_cover {
                    let rgba = match img.pixels.as_ref() {
                        render::image_edit::Pixels::U8(v) => {
                            std::borrow::Cow::Borrowed(v.as_slice())
                        }
                        other => std::borrow::Cow::Owned(other.to_rgba8()),
                    };
                    let pixel_buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                        &rgba, img.width, img.height,
                    );
                    ui.set_audio_cover(slint::Image::from_rgba8(pixel_buf));
                    ui.set_audio_has_cover(true);
                } else {
                    ui.set_media_mode(1);
                    ui.set_has_image(true);
                    ui.set_has_audio(false);
                    ui.set_has_video(false);
                    *current_media.borrow_mut() =
                        Some((PathBuf::from(&img.path), router::MediaKind::Image));
                    if !page_navigation {
                        profile.opened(&ui, Path::new(&img.path), None, 0, false);
                    }
                    ui.set_file_title(img.path.clone().into());
                }
                ui.set_status_text(String::new().into());
                renderer.borrow_mut().image_pass_mut().set_decoded(img);
                if animated {
                    ui.invoke_animation_source(true);
                }
                if !is_cover {
                    editor.borrow_mut().on_image_loaded();
                    if !page_navigation {
                        spawn_prefetch(&prefetch_cache, &playlist, &current_media, &first_frame);
                    }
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
                    refresh_info_panel(
                        &ui,
                        &renderer,
                        &player,
                        &current_media,
                        &audio_info,
                        &gps_slot,
                    );
                    ui.set_info_open(true);
                }
                ui.window().request_redraw();
            },
        )
    };

    let poll = {
        let removed = Rc::clone(&removed_tracks);
        let playlist_pending = Rc::clone(&playlist_pending);
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        let apply = Rc::clone(&apply_image);
        let previous = previous_image.clone();
        let queue_rollback = image_queue_rollback.clone();
        let scan = spawn_playlist_scan.clone();
        let editor = Rc::clone(&editor);
        let tiff_pending = Rc::clone(&tiff_pending);
        let upgrade_rx = upgrade_rx.clone();
        move || {
            let Some(ui) = poll_ui.upgrade() else { return };

            // Готовые плейлисты из фонового скана (см. spawn_playlist_scan):
            // пересборка ленты + заявки на миниатюры видимого окна.
            while ui.get_media_mode() != 2
                && let Ok((id, mut pl)) = poll_playlist_rx.try_recv()
            {
                if id != poll_scan_id.get() {
                    continue;
                }
                playlist_pending.set(false);
                let old = poll_playlist.borrow();
                for path in removed.borrow().iter() {
                    pl.remove(path);
                }
                pl.inherit_playback(&old);
                drop(old);
                *poll_playlist.borrow_mut() = pl;
                ui.global::<Collection>().invoke_project(0, false);
                if ui.get_batch_open() {
                    ui.invoke_batch_refresh();
                }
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

            if tiff_pending
                .borrow()
                .as_ref()
                .is_some_and(|p| p.0 != poll_generation.load(Ordering::Acquire))
            {
                tiff_pending.borrow_mut().take();
                ui.set_tiff_page_busy(false);
            }
            while let Ok((gen_id, result)) = decode_rx.try_recv() {
                if gen_id != poll_generation.load(Ordering::Acquire) {
                    continue;
                }
                pending.set(None);
                let page = tiff_pending.borrow_mut().take();
                if let Some((_, path, index, version)) = page {
                    match result {
                        Ok(img)
                            if Path::new(&img.path) == path
                                && img.page_index() == index
                                && img.file_version == Some(version) =>
                        {
                            apply(gen_id, img, true);
                        }
                        Ok(_) => ui.set_status_text("Document page source changed".into()),
                        Err(err) => ui.set_status_text(format!("Document: {err}").into()),
                    }
                    ui.set_tiff_page_busy(false);
                    continue;
                }
                match result {
                    Ok(img) => {
                        apply(gen_id, img, false);
                    }
                    Err(err) => {
                        ui.set_rename_open(false);
                        ui.set_overwrite_open(false);
                        let rollback = queue_rollback.borrow_mut().take();
                        if let Some(snapshot) = previous.borrow_mut().take() {
                            project_document_pager(&ui, Some(&snapshot.img));
                            let path = PathBuf::from(&snapshot.img.path);
                            ui.set_file_title(snapshot.img.path.as_str().into());
                            *poll_current_media.borrow_mut() =
                                Some((path.clone(), router::MediaKind::Image));
                            poll_renderer
                                .borrow_mut()
                                .image_pass_mut()
                                .restore_edit(snapshot);
                            editor.borrow_mut().on_image_loaded();
                            ui.invoke_animation_source(true);
                            if let Some((before, replaced)) = rollback {
                                if restore_image_queue(
                                    &mut poll_playlist.borrow_mut(),
                                    before,
                                    replaced.as_deref(),
                                ) {
                                    poll_scan_id.set(poll_scan_id.get().wrapping_add(1));
                                    playlist_pending.set(false);
                                }
                                // Never replace a newer live explicit queue by rescanning a folder.
                                sync_filmstrip(&ui, &poll_playlist, &poll_thumbs);
                                ui.global::<Collection>().invoke_project(0, false);
                            } else {
                                scan(path);
                            }
                            ui.window().request_redraw();
                        } else if ui.get_media_mode() == 1 {
                            if let Some((before, replaced)) = rollback {
                                if restore_image_queue(
                                    &mut poll_playlist.borrow_mut(),
                                    before,
                                    replaced.as_deref(),
                                ) {
                                    poll_scan_id.set(poll_scan_id.get().wrapping_add(1));
                                    playlist_pending.set(false);
                                }
                                ui.global::<Collection>().invoke_project(0, false);
                            }
                            project_document_pager(&ui, None);
                            poll_renderer.borrow_mut().clear_image();
                            *poll_current_media.borrow_mut() = None;
                            ui.set_media_mode(0);
                            ui.set_file_title(Default::default());
                            ui.set_has_image(false);
                        }
                        ui.set_status_text(format!("Ошибка: {err}").into());
                    }
                }
            }

            while let Ok((id, result)) = upgrade_rx.try_recv() {
                if id != poll_generation.load(Ordering::Acquire) {
                    continue;
                }
                if tiff_pending.borrow().is_some() {
                    continue;
                }
                pending.set(None);
                let Ok(full_img) = result else { continue };
                let pass = poll_renderer.borrow();
                let is_current = pass.image_pass().active_image().is_some_and(|img| {
                    img.path == full_img.path
                        && img.page_index() == full_img.page_index()
                        && img.meta.archive_page == full_img.meta.archive_page
                        && img.file_version == full_img.file_version
                });
                let is_proxy = pass.image_pass().is_proxy();
                drop(pass);
                if is_current && is_proxy {
                    tracing::info!(target: "app", path = %full_img.path, "апгрейд прокси до полного разрешения завершён");
                    poll_renderer
                        .borrow_mut()
                        .image_pass_mut()
                        .upgrade_to_full(full_img);
                    if ui.get_eyedropper_active() {
                        editor
                            .borrow_mut()
                            .eyedropper_move(ui.get_last_mouse_x(), ui.get_last_mouse_y());
                    }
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
            if !decode_poll_needed(
                poll_generation.load(Ordering::Acquire),
                pending.get(),
                tiff_pending.borrow().is_some(),
            ) && decode_rx.is_empty()
                && upgrade_rx.is_empty()
                && (!playlist_pending.get() || ui.get_media_mode() == 2)
            {
                timer.stop();
            }
        }
    };
    let poll = Rc::new(poll);

    // Включение таймера опроса результатов (общий для изображений и обложек).
    let start_poll = {
        let generation = Arc::clone(&image_generation);
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        let poll = Rc::clone(&poll);
        move || {
            pending.set(Some(generation.load(Ordering::Acquire)));
            timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), {
                let poll = Rc::clone(&poll);
                move || poll()
            });
        }
    };
    *start_poll_slot.borrow_mut() = Some(Rc::new(start_poll.clone()));

    // Запуск декода через 1-слотовый mailbox (новейший запрос отменяет старые).
    let spawn_decode = {
        let mailbox = Arc::clone(&image_mailbox);
        let start_poll = start_poll.clone();
        Rc::new(move |path: PathBuf| {
            mailbox.submit(path);
            start_poll();
        })
    };

    // Декод обложки аудиотрека из памяти метаданных.
    let spawn_cover_decode = {
        let tx = decode_tx.clone();
        let decode = latest::latest_worker("cover-decode", move |(id, cover): (u64, Vec<u8>)| {
            let result = audio::tracklist::decode_cover(&cover);
            prof::mark_once("decode: обложка декодирована");
            if let Err(err) = &result {
                tracing::warn!(target: "audio", error = %err, "декодирование обложки не удалось");
            }
            let _ = tx.send((id, result));
        });
        let start_poll = start_poll.clone();
        let gen_counter = Arc::clone(&image_generation);
        Rc::new(move |cover: Vec<u8>| {
            let gen_id = gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
            start_poll();
            decode((gen_id, cover));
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
        let previous = previous_image.clone();
        let editor = Rc::clone(&editor);
        let current_media = Rc::clone(&current_media);
        let upgrade = Rc::clone(&upgrade_timer);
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
        let tiff_pending = Rc::clone(&tiff_pending);
        let repeat_timer = Rc::clone(&repeat_timer);
        let ui = ui.as_weak();
        Rc::new(move |path: PathBuf, is_rapid: bool| {
            let t0 = Instant::now();
            let t_ui0 = Instant::now();
            image_generation.fetch_add(1, Ordering::SeqCst);
            tiff_pending.borrow_mut().take();
            if let Some(ui) = ui.upgrade() {
                ui.set_tiff_page_busy(false);
                project_document_pager(&ui, None);
                ui.invoke_animation_source(false);
            }
            upgrade.stop();
            if previous.borrow().is_none() && !editor.borrow().is_dirty() {
                *previous.borrow_mut() = renderer.borrow().image_pass().edit_snapshot();
            }
            editor.borrow_mut().reset_for_new_file();
            renderer.borrow_mut().clear_image();
            *current_media.borrow_mut() = None;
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
            let cached_img = (!archive::is_archive_path(&path))
                .then(|| prefetch_cache.get(&path))
                .flatten();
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
                apply_image(gen_id, img, false);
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
    let audio_edit_history = Rc::new(RefCell::new(audio::edit::AudioEditHistory::default()));
    let pending_leave = Rc::new(RefCell::new(None));
    let discarding = Rc::new(Cell::new(false));
    // Decide before moving the playlist cursor or invalidating the current document.
    #[cfg(windows)]
    let accepted_exit = Rc::new(Cell::new(false));
    // Bound all three snapshot modes together. Never exit during publication.
    let slots = [
        Rc::new(slint::Timer::default()),
        Rc::new(slint::Timer::default()),
    ];
    let can_leave: Rc<dyn Fn(LeaveImage) -> bool> = {
        let gapless_fence = gapless_fence.clone();
        let saves = slots.clone();
        #[cfg(windows)]
        let accepted_exit = accepted_exit.clone();
        let history = Rc::clone(&audio_edit_history);
        let pending = Rc::clone(&pending_leave);
        let discard = Rc::clone(&discarding);
        let editor = Rc::clone(&editor);
        let busy = Rc::clone(&fs_busy);
        let weak = ui.as_weak();
        Rc::new(move |action| {
            fence_gapless(&gapless_fence);
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            if pending.borrow().is_some() || ui.global::<ColorPresets>().get_busy() {
                return false;
            }
            ui.global::<ColorPresets>().set_opened(false);
            if action.closes() && saves.iter().any(|slot| slot.running()) {
                ui.set_status_text("Дождитесь сохранения снимков".into());
                return false;
            }
            if action.closes() && ui.global::<ExportPanel>().get_busy() {
                #[cfg(windows)]
                if matches!(action, LeaveImage::Restart) {
                    return false;
                }
                ui.global::<ExportPanel>().set_close_prompt(true);
                return false;
            }
            if busy.get()
                || ui.global::<SavedLists>().get_busy()
                || editor.borrow().is_busy()
                || ui.get_audio_export_exporting()
                || action.waits_for_batch(ui.get_batch_running())
            {
                ui.set_status_text("Дождитесь завершения операции".into());
                return false;
            }
            if action.closes() {
                ui.set_rename_open(false);
                ui.set_overwrite_open(false);
            } else if ui.get_rename_open() || ui.get_overwrite_open() || ui.get_save_open() {
                return false;
            }
            if !discard.get() && (editor.borrow().is_dirty() || history.borrow().is_dirty()) {
                tracing::info!(target:"app", "unsaved image transition held");
                *pending.borrow_mut() = Some(action);
                ui.set_unsaved_open(true);
                return false;
            }
            #[cfg(windows)]
            accepted_exit.set(action.closes());
            true
        })
    };
    ui.on_tiff_page_step({
        let renderer = Rc::clone(&renderer);
        let pending = Rc::clone(&tiff_pending);
        let can_leave = Rc::clone(&can_leave);
        let start_poll = start_poll.clone();
        let mailbox = Arc::clone(&image_mailbox);
        let weak = ui.as_weak();
        move |step| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_media_mode() != 1
                || ui.get_tiff_page_busy()
                || !matches!(step, -1 | 1)
                || !can_leave(LeaveImage::TiffPage(step))
            {
                return;
            }
            let render = renderer.borrow();
            let Some(img) = render.image_pass().active_image() else {
                return;
            };
            let Some(page) = img.document_page() else {
                return;
            };
            let Some(index) = tiff_step(page.index, page.count, step) else {
                return;
            };
            let Some(version) = img.file_version else {
                return;
            };
            let path = PathBuf::from(&img.path);
            let generation = mailbox.submit_page(path.clone(), index, version);
            *pending.borrow_mut() = Some((generation, path, index, version));
            ui.set_tiff_page_busy(true);
            start_poll();
        }
    });
    let advance_track_slot = Rc::new(RefCell::new(None::<Rc<dyn Fn(isize)>>));
    let nav_image: Rc<dyn Fn(isize)> = {
        let advance_track_slot = advance_track_slot.clone();
        let can_leave = Rc::clone(&can_leave);
        let playlist = Rc::clone(&playlist);
        let switch_image = Rc::clone(&switch_image);
        let queue_rollback = image_queue_rollback.clone();
        let last_nav_time = Rc::new(Cell::new(
            Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        ));
        Rc::new(move |dir: isize| {
            if playlist.borrow().is_explicit_mixed() {
                if let Some(advance) = advance_track_slot.borrow().as_ref() {
                    advance(dir);
                }
                return;
            }
            if !can_leave(LeaveImage::Step(dir)) {
                return;
            }
            let next = {
                let mut pl = playlist.borrow_mut();
                if pl.curated() && queue_rollback.borrow().is_none() {
                    queue_rollback.replace(Some((pl.clone(), None)));
                }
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
    let tag_source = Rc::new(RefCell::new(None));
    enum FsEvent {
        Tags {
            path: PathBuf,
            saved: bool,
            result: anyhow::Result<Box<audio::tags::AudioMetadataTags>>,
        },
        Trashed {
            old: PathBuf,
            result: anyhow::Result<PathBuf>,
        },
        Renamed {
            old: PathBuf,
            new: PathBuf,
            result: anyhow::Result<()>,
        },
    }
    let (fs_tx, fs_rx) = crossbeam_channel::bounded::<FsEvent>(4);

    // Файлы, выбранные для пакета («Выбрать файлы…»).
    let batch_files: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let (batch_tx, batch_rx) = crossbeam_channel::bounded::<batch::BatchEvent>(64);
    let batch_busy = Rc::new(Cell::new(false));
    let batch_progress: Rc<RefCell<Option<Arc<batch::BatchProgress>>>> =
        Rc::new(RefCell::new(None));

    // ---- Плеер, плейлист, таймеры ----
    let audio_timer = Rc::new(slint::Timer::default());
    let viz_timer = Rc::new(slint::Timer::default());
    let viz_processor = Rc::new(RefCell::new(None::<audio::visualizer::VisualizerProcessor>));

    let export_formats = Rc::new(RefCell::new(Vec::<audio::export::AudioExportFormat>::new()));
    let export_cancel_flag = Rc::new(RefCell::new(None::<Arc<AtomicBool>>));
    let loop_a: Rc<Cell<Option<u64>>> = Rc::new(Cell::new(None));
    let loop_b: Rc<Cell<Option<u64>>> = Rc::new(Cell::new(None));
    let video_trim = Rc::new(RefCell::new(video_tools::VideoTrimSelection::default()));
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
    // ---- Видео-инструменты: стек правок, кроп, геометрия панели ----
    // Неразрушающий стек правок видео (undo/redo/сброс, «До/После»).
    let video_history: Rc<RefCell<video_tools::VideoEditHistory>> =
        Rc::new(RefCell::new(video_tools::VideoEditHistory::default()));
    presets::install(&ui, editor.clone(), renderer.clone(), video_history.clone());
    // Активная рамка кропа (редактирование; применяется по «Применить»).
    let video_crop_editing: Rc<RefCell<Option<video_tools::CropRect>>> =
        Rc::new(RefCell::new(None));
    // Жест кропа: ручка + стартовая рамка + стартовая точка.
    let video_crop_drag: Rc<RefCell<Option<VideoCropDrag>>> = Rc::new(RefCell::new(None));
    // Пресет пропорций кропа (0 — свободно).
    let video_crop_ratio: Rc<Cell<i32>> = Rc::new(Cell::new(0));

    // Only one retained frame may be outstanding. UI polling is scoped to the open popup.
    {
        use render::video_pass::{MinimapCapture, MinimapKey};
        let (jobs, requests) = crossbeam_channel::bounded::<(u64, MinimapCapture)>(1);
        let (results, done) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            while let Ok((epoch, capture)) = requests.recv() {
                let pixels = media::snapshot::render_minimap_rgba(&capture);
                if results.send((epoch, capture.key, pixels)).is_err() {
                    break;
                }
            }
        });
        let epoch = Rc::new(Cell::new(0u64));
        let inflight = Rc::new(Cell::new(false));
        let last_attempt = Rc::new(RefCell::new(None::<MinimapKey>));
        let displayed = Rc::new(RefCell::new(None::<MinimapKey>));
        let timer = Rc::new(slint::Timer::default());
        let tick = {
            let weak = ui.as_weak();
            let renderer = Rc::clone(&renderer);
            let epoch = Rc::clone(&epoch);
            let inflight = Rc::clone(&inflight);
            let last_attempt = Rc::clone(&last_attempt);
            let displayed = Rc::clone(&displayed);
            Rc::new(move || {
                let Some(ui) = weak.upgrade() else { return };
                if !ui.get_video_zoom_open() || ui.get_media_mode() != 3 || ui.get_video_crop_open()
                {
                    return;
                }
                let (key, geometry) = {
                    let render = renderer.borrow();
                    let pass = render.video_pass();
                    (pass.minimap_key(), pass.viewport_geometry())
                };
                if displayed.borrow().is_some() && ui.get_video_minimap_image().size().width == 0 {
                    displayed.borrow_mut().take();
                    last_attempt.borrow_mut().take();
                    epoch.set(epoch.get().wrapping_add(1));
                }
                if displayed.borrow().as_ref().is_some_and(|old| {
                    !key.as_ref().is_some_and(|current| {
                        if ui.get_playing() {
                            current.same_context(old)
                        } else {
                            current == old
                        }
                    })
                }) {
                    displayed.borrow_mut().take();
                    clear_video_minimap(&ui);
                }
                if let Ok((answer_epoch, answer_key, pixels)) = done.try_recv() {
                    inflight.set(false);
                    if key.as_ref().is_some_and(|current| {
                        minimap_result_current(
                            answer_epoch,
                            epoch.get(),
                            ui.get_playing(),
                            current.same_context(&answer_key),
                            current == &answer_key,
                        )
                    }) {
                        if let Ok((rgba, width, height)) = pixels {
                            let buffer =
                                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                    &rgba, width, height,
                                );
                            ui.set_video_minimap_image(slint::Image::from_rgba8(buffer));
                            *displayed.borrow_mut() = Some(answer_key);
                        } else {
                            displayed.borrow_mut().take();
                            clear_video_minimap(&ui);
                        }
                    }
                }
                sync_video_view(&ui, &renderer);
                ui.set_video_minimap_valid(geometry.is_some() && displayed.borrow().is_some());
                let fresh_key = key.filter(|key| last_attempt.borrow().as_ref() != Some(key));
                if !inflight.get()
                    && let Some(key) = fresh_key
                    && let Some(capture) = renderer.borrow().video_pass().minimap_capture()
                    && jobs.try_send((epoch.get(), capture)).is_ok()
                {
                    inflight.set(true);
                    *last_attempt.borrow_mut() = Some(key);
                }
            })
        };
        let weak = ui.as_weak();
        ui.on_video_zoom_open_changed(move |open| {
            let Some(ui) = weak.upgrade() else { return };
            epoch.set(epoch.get().wrapping_add(1));
            last_attempt.borrow_mut().take();
            displayed.borrow_mut().take();
            clear_video_minimap(&ui);
            timer.stop();
            if open {
                let tick = Rc::clone(&tick);
                tick();
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(300),
                    move || tick(),
                );
            }
        });
    }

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
    {
        // Один воркер метаданных панели «Треки»: последовательно читает
        // теги/длительность/мини-обложки 40×40 (lofty + zune-image +
        // fast_image_resize; FFmpeg не инициализируется - инвариант №2),
        // результаты - в канал. Запускается один раз, работает только пока
        // панель открыта подаёт заявки.
        let tx = track_res_tx.clone();
        std::thread::spawn(move || {
            while let Ok(path) = track_jobs_rx.recv() {
                let meta = match audio::tracklist::read_track_meta(&path) {
                    Ok(m) => Some(m),
                    Err(err) => {
                        tracing::warn!(target: "audio", path = %path.display(), error = %err, "метаданные трека не прочитаны");
                        None
                    }
                };
                if tx.send((path, meta)).is_err() {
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
            timer.start(slint::TimerMode::SingleShot, Duration::from_secs(2), {
                let weak = weak.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_toast(String::new().into());
                    }
                }
            });
        })
    };

    // Слайдшоу: тик листает следующее изображение; открытые панели
    // редактора/диалоги или уход из режима фото ставят на паузу.
    // `open_image` определяется раньше контроллеров - через слот выше.
    let start_slideshow: Rc<dyn Fn()> = {
        let editor = Rc::clone(&editor);
        let busy = Rc::clone(&fs_busy);
        let timer = Rc::clone(&slideshow_timer);
        let weak = ui.as_weak();
        let queue_rollback = image_queue_rollback.clone();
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
            let editor = Rc::clone(&editor);
            let busy = Rc::clone(&busy);
            let tick_timer = Rc::clone(&timer);
            let weak2 = weak.clone();
            let playlist2 = Rc::clone(&playlist);
            let thumbs2 = Rc::clone(&thumbs);
            let queue_rollback = queue_rollback.clone();
            let open_slot = Rc::clone(&open_image_slot);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(interval_ms),
                move || {
                    let Some(ui) = weak2.upgrade() else {
                        tick_timer.stop();
                        return;
                    };
                    // Пауза: открытые панели или уход из режима фото.
                    let panel_open = editor.borrow().is_dirty()
                        || editor.borrow().is_busy()
                        || busy.get()
                        || ui.get_source_dialog_open()
                        || ui.get_unsaved_open()
                        || ui.get_crop_open()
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
                    let next = {
                        let mut pl = playlist2.borrow_mut();
                        if pl.curated() && queue_rollback.borrow().is_none() {
                            queue_rollback.replace(Some((pl.clone(), None)));
                        }
                        pl.step_kind(1, router::MediaKind::Image).cloned()
                    };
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
    let start_viz_slot: LateFnSlot = Rc::new(RefCell::new(None));
    let run_start_viz = |slot: &LateFnSlot| {
        if let Some(start) = slot.borrow().as_ref() {
            start();
        }
    };

    // Reuse the playback tick. Paused sessions get an immediate sample on
    // opening the overlay or completing a paused seek, without a new timer.
    {
        let weak = ui.as_weak();
        let player = player.clone();
        let renderer = renderer.clone();
        let last = Cell::new(None::<Instant>);
        ui.on_video_stats_refresh(move |force| {
            if !force
                && last
                    .get()
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
            {
                return;
            }
            let Some(ui) = weak.upgrade() else { return };
            let hardware = player
                .borrow()
                .video_session()
                .is_some_and(|s| s.hw_flag.load(Ordering::Relaxed));
            let text = renderer.borrow().video_pass().diagnostics(hardware);
            last.set(Some(Instant::now()));
            ui.set_video_stats_text(text.into());
        });
    }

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
        let video_trim = Rc::clone(&video_trim);
        Rc::new(move || {
            let renderer = Rc::clone(&renderer);
            let player = Rc::clone(&player);
            let weak = weak.clone();
            let hud_last = Rc::clone(&hud_last);
            let video_trim = Rc::clone(&video_trim);
            let tick_timer = Rc::clone(&timer);
            let tick = move || {
                video_tick(
                    &renderer,
                    &player,
                    &weak,
                    &hud_last,
                    &video_trim,
                    &tick_timer,
                )
            };
            timer.start(
                slint::TimerMode::Repeated,
                render::video_pass::VIDEO_TICK,
                tick,
            );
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
        let queue = playlist.clone();
        let thumbs = thumbs.clone();
        let wake_hud = Rc::clone(&wake_hud);
        let current_media = Rc::clone(&current_media);
        let audio_info = Rc::clone(&audio_info);
        let editor = Rc::clone(&editor);
        Rc::new(move |path: &Path| {
            let Some(ui) = ui.upgrade() else { return };
            player.borrow_mut().stop();
            audio_timer.stop();
            video_timer.stop();
            ui.set_media_mode(1);
            ui.set_has_image(true);
            ui.set_has_audio(false);
            ui.set_has_video(false);
            ui.set_subtitle_text(String::new().into());
            ui.set_playing(false);
            ui.set_track_title(String::new().into());
            // Явная смена режима: остаточный кадр видео очищается гарантированно
            // (баг «фото не появляется после видео»), image-пасс тоже пуст до
            // прихода декода.
            renderer
                .borrow_mut()
                .set_media_mode(render::ActiveMediaMode::Image);
            // Редактор: новый файл - сброс undo/режимов.
            renderer.borrow_mut().clear_image();
            editor.borrow_mut().reset_for_new_file();
            // Панель «ⓘ»: источник - изображение, аудио-характеристик нет.
            // Only a successful decode can establish a target for F2 or Ctrl+S.
            *current_media.borrow_mut() = None;
            ui.set_rename_open(false);
            ui.set_overwrite_open(false);
            *audio_info.borrow_mut() = None;
            spawn_playlist_scan(path.to_path_buf());
            if queue.borrow().curated() && ui.get_filmstrip_open() {
                sync_filmstrip(&ui, &queue, &thumbs);
            }
            wake_hud();
        })
    };

    // Открытие медиафайла: классификация, плейлист, декод/воспроизведение.
    let reload_resources = resources::install(&ui, &profile);
    let music_pending = Rc::new(Cell::new(false));
    let open_resolved: router::ResolvedOpen = {
        let gapless_session = gapless_session.clone();
        let gapless_fence = gapless_fence.clone();
        let pending = music_pending.clone();
        let queue_rollback = image_queue_rollback.clone();
        let scan_id = playlist_generation.clone();
        let scan_pending = playlist_pending.clone();
        let profile = profile.clone();
        let reload = reload_resources.clone();
        let pause_show = pause_slideshow.clone();
        let early_video = Rc::clone(&early_video);
        let first = Cell::new(true);
        let can_leave = Rc::clone(&can_leave);
        let history = Rc::clone(&audio_edit_history);
        let generation = Arc::clone(&image_generation);
        let tiff_pending = Rc::clone(&tiff_pending);
        let repeat = Rc::clone(&repeat_timer);
        let upgrade = Rc::clone(&upgrade_timer);
        let editor = Rc::clone(&editor);
        let show_image_ui = Rc::clone(&show_image_ui);
        let ui = ui.as_weak();
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let spawn_decode = Rc::clone(&spawn_decode);
        let audio_timer = Rc::clone(&audio_timer);
        let wake_hud = Rc::clone(&wake_hud);
        let start_audio_poll = Rc::clone(&start_audio_poll_slot);
        let start_viz = Rc::clone(&start_viz_slot);
        let video_timer = Rc::clone(&video_timer);
        let start_video_timer = Rc::clone(&start_video_timer);
        let video_prefs = Rc::clone(&video_prefs);
        let spawn_playlist_scan = Rc::clone(&spawn_playlist_scan);
        let current_media = Rc::clone(&current_media);
        let audio_info = Rc::clone(&audio_info);
        let loop_a = Rc::clone(&loop_a);
        let loop_b = Rc::clone(&loop_b);
        let playlist = Rc::clone(&playlist);
        let track_metas = Rc::clone(&track_metas);
        let track_meta_in_flight = Rc::clone(&track_meta_in_flight);
        let track_meta_pending = Rc::clone(&track_meta_pending);
        let track_jobs = track_jobs_tx.clone();
        let start_aux = Rc::clone(&start_aux);
        let video_trim = Rc::clone(&video_trim);
        let video_history = Rc::clone(&video_history);
        let video_crop_editing = Rc::clone(&video_crop_editing);
        let video_crop_drag = Rc::clone(&video_crop_drag);
        let video_crop_ratio = Rc::clone(&video_crop_ratio);
        let renderer = Rc::clone(&renderer);
        Rc::new(move |path: PathBuf, kind: Option<router::MediaKind>| {
            fence_gapless(&gapless_fence);
            let Some(ui) = ui.upgrade() else { return };
            if router::is_playlist(&path) {
                playlists::open(&ui, &path);
                return;
            }
            let Some(route) = kind else {
                ui.set_status_text("Неподдерживаемый тип файла".into());
                return;
            };
            if ui.global::<Collection>().get_opened() {
                ui.global::<Collection>().invoke_dismiss();
            }
            if !can_leave(LeaveImage::Open(path.clone(), route)) {
                return;
            }
            // Explicit navigators have already moved the cursor. An unrelated
            // direct open supersedes a pending transition and its rollback.
            if !playlist
                .borrow()
                .current()
                .is_some_and(|file| file.path == path && file.kind == route)
            {
                queue_rollback.borrow_mut().take();
            }
            gapless_session.set(gapless_session.get().wrapping_add(1));
            profile.checkpoint(player.borrow().position_us());
            video_trim.borrow_mut().reset_for_source(None);
            sync_video_trim(&ui, &video_trim.borrow());
            pending.set(kind == Some(router::MediaKind::Audio));
            generation.fetch_add(1, Ordering::SeqCst);
            tiff_pending.borrow_mut().take();
            ui.set_tiff_page_busy(false);
            project_document_pager(&ui, None);
            ui.invoke_animation_source(false);
            audio::waveform::cancel_waveform();
            *history.borrow_mut() = Default::default();
            ui.set_video_zoom_open(false);
            ui.set_video_zoom_percent(100);
            ui.set_settings_open(false);
            ui.set_audio_eq_open(false);
            ui.set_audio_speed_open(false);
            ui.set_audio_vol_open(false);
            ui.set_video_speed_open(false);
            ui.set_video_geo_open(false);
            ui.set_video_color_open(false);
            ui.set_video_crop_open(false);
            if kind != Some(router::MediaKind::Audio) {
                player.borrow().set_visualizer_enabled(false);
            }
            if kind != Some(router::MediaKind::Image) {
                pause_show();
                previous_image.borrow_mut().take();
            } else if ui.get_media_mode() == 1
                && previous_image.borrow().is_none()
                && !editor.borrow().is_dirty()
            {
                *previous_image.borrow_mut() = renderer.borrow().image_pass().edit_snapshot();
            }
            repeat.stop();
            upgrade.stop();
            editor.borrow_mut().reset_for_new_file();
            tracing::info!(target: "app", path = %path.display(), "открытие медиафайла");
            match kind {
                Some(router::MediaKind::Image) => {
                    ui.set_audio_has_waveform(false);
                    ui.set_audio_waveform_points(slint::ModelRc::new(slint::VecModel::default()));
                    ui.set_audio_viz_open(false);
                    ui.set_audio_edit_open(false);
                    ui.set_audio_edit_playing_selection(false);
                    ui.set_audio_export_open(false);
                    ui.set_audio_tags_open(false);
                    ui.set_audio_cover_zoomed(false);
                    show_image_ui(&path);
                    spawn_decode(path);
                }
                Some(router::MediaKind::Audio) => {
                    // Скрыть старое изображение: обложка придёт из метаданных.
                    ui.set_audio_track_title(Default::default());
                    ui.set_audio_artist(Default::default());
                    ui.set_audio_album(Default::default());
                    ui.set_audio_year(Default::default());
                    ui.set_audio_format_badge(Default::default());
                    ui.set_position_sec(0.);
                    ui.set_duration_sec(0.);
                    ui.set_position_text("0:00".into());
                    ui.set_duration_text("0:00".into());
                    ui.set_media_mode(2);
                    ui.set_has_image(false);
                    ui.set_has_audio(true);
                    ui.set_has_video(false);
                    ui.set_subtitle_text(String::new().into());
                    video_timer.stop();
                    loop_a.set(None);
                    loop_b.set(None);
                    player.borrow().set_loop(None, None);
                    ui.set_audio_has_loop_a(false);
                    ui.set_audio_has_loop_b(false);
                    ui.set_audio_loop_a_sec(0.0);
                    ui.set_audio_loop_b_sec(0.0);
                    ui.set_audio_loop_a_text("".into());
                    ui.set_audio_loop_b_text("".into());
                    ui.set_audio_has_waveform(false);
                    ui.set_audio_waveform_points(slint::ModelRc::new(slint::VecModel::default()));
                    ui.set_audio_edit_open(false);
                    ui.set_audio_edit_playing_selection(false);
                    ui.set_audio_export_open(false);
                    ui.set_audio_tags_open(false);
                    ui.set_audio_cover_zoomed(false);
                    ui.set_audio_has_cover(false);
                    ui.set_audio_cover(slint::Image::default());
                    // Явная смена режима: видео-пасс (остаточный кадр) очищен,
                    // старая картинка/обложка тоже.
                    renderer
                        .borrow_mut()
                        .set_media_mode(render::ActiveMediaMode::Image);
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
                    let opened = player.borrow_mut().play(
                        &path,
                        profile.may_resume(&path),
                        profile.read().opening_level(),
                    );
                    ui.set_volume(player.borrow().volume());
                    match opened {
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
                            // Асинхронное построение карты пиков волновой формы (без блокировки UI и cold start)
                            let ui_w = ui.as_weak();
                            audio::waveform::request_waveform(
                                path.clone(),
                                240,
                                move |peaks, generation| {
                                    let ui_w = ui_w.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = ui_w.upgrade() {
                                            if !audio::waveform::is_current(generation) {
                                                return;
                                            }
                                            let pts: Vec<WaveformPoint> = peaks
                                                .iter()
                                                .map(|p| WaveformPoint {
                                                    min: p.min,
                                                    max: p.max,
                                                })
                                                .collect();
                                            ui.set_audio_waveform_points(slint::ModelRc::new(
                                                slint::VecModel::from(pts),
                                            ));
                                            ui.set_audio_has_waveform(true);
                                        }
                                    });
                                },
                            );
                            wake_hud();
                            run_start_audio_poll(&start_audio_poll);
                            if ui.get_audio_viz_open() {
                                run_start_viz(&start_viz);
                            }
                            // Панель «Треки»: новый текущий трек - мгновенная
                            // пересборка (подсветка + автоскролл) и заявки
                            // метаданных для окна вокруг нового индекса.
                            if ui.get_audio_list_open() {
                                sync_audio_list(&ui, &playlist, &track_metas);
                                if request_track_meta(
                                    &playlist,
                                    &track_metas,
                                    &track_meta_in_flight,
                                    &track_meta_pending,
                                    &track_jobs,
                                ) > 0
                                {
                                    start_aux();
                                }
                            }
                            ui.window().request_redraw();
                        }
                        Err(err) => {
                            rollback_failed_open(
                                &ui,
                                &playlist,
                                &queue_rollback,
                                &scan_id,
                                &scan_pending,
                            );
                            pending.set(false);
                            player.borrow_mut().stop();
                            ui.set_playing(false);
                            ui.set_has_audio(false);
                            ui.set_media_mode(0);
                            ui.set_file_title(Default::default());
                            ui.set_track_title(Default::default());
                            *current_media.borrow_mut() = None;
                            audio_timer.stop();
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
                    ui.set_media_mode(3);
                    ui.set_has_image(false);
                    ui.set_has_audio(false);
                    ui.set_has_video(true);
                    ui.set_subtitle_text(String::new().into());
                    ui.set_audio_has_waveform(false);
                    ui.set_audio_waveform_points(slint::ModelRc::new(slint::VecModel::default()));
                    ui.set_audio_viz_open(false);
                    ui.set_audio_edit_open(false);
                    ui.set_audio_edit_playing_selection(false);
                    ui.set_audio_export_open(false);
                    ui.set_audio_tags_open(false);
                    ui.set_audio_cover_zoomed(false);
                    // Панели видео-инструментов закрыты, правки сброшены
                    // (новый файл — нейтральный стек; VideoPass.clear также
                    // сбрасывает свои правки при подключении источника).
                    ui.set_video_compare_active(false);
                    *video_crop_editing.borrow_mut() = None;
                    *video_crop_drag.borrow_mut() = None;
                    video_crop_ratio.set(0);
                    ui.set_video_crop_ratio_index(0);
                    ui.set_video_crop_size_text(String::new().into());
                    video_history.borrow_mut().reset();
                    sync_video_edits(&ui, &renderer, &video_history);
                    // Петля A <-> B — состояние конкретного файла.
                    loop_a.set(None);
                    loop_b.set(None);
                    ui.set_audio_has_loop_a(false);
                    ui.set_audio_has_loop_b(false);
                    ui.set_audio_loop_a_sec(0.0);
                    ui.set_audio_loop_b_sec(0.0);
                    ui.set_audio_loop_a_text("".into());
                    ui.set_audio_loop_b_text("".into());
                    // Явная смена режима: старая картинка/обложка очищена.
                    renderer
                        .borrow_mut()
                        .set_media_mode(render::ActiveMediaMode::Video);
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
                        *prefs = VideoPrefs {
                            path: Some(path.clone()),
                            ..Default::default()
                        };
                    }
                    reload();
                    let opts = video_prefs.borrow().to_options();
                    let opened = player.borrow_mut().play_video(
                        &path,
                        opts,
                        profile.read().opening_level(),
                        if first.replace(false) {
                            early_video.take()
                        } else {
                            None
                        },
                    );
                    ui.set_volume(player.borrow().volume());
                    match opened {
                        Ok(info) => {
                            queue_rollback.borrow_mut().take();
                            ui.set_has_audio(info.has_audio);
                            ui.set_has_video(true);
                            video_trim.borrow_mut().reset_for_source(info.duration_us);
                            sync_video_trim(&ui, &video_trim.borrow());
                            attach_video(
                                &ui,
                                &player.borrow(),
                                &renderer,
                                &video_prefs,
                                &path,
                                &info,
                            );
                            let title = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("видео")
                                .to_string();
                            ui.set_file_title(title.clone().into());
                            ui.set_track_title(title.into());
                            ui.set_status_text(String::new().into());
                            let dur = info.duration_us.unwrap_or(0);
                            chapter_rows(&ui, &info);
                            ui.set_duration_sec(dur as f32 / 1.0e6);
                            ui.set_duration_text(fmt_time(dur).into());
                            ui.set_position_sec(0.0);
                            ui.set_position_text("0:00".into());
                            ui.set_playing(true);
                            profile.opened(&ui, &path, info.source_version, dur, true);
                            wake_hud();
                            run_start_audio_poll(&start_audio_poll);
                            // Таймер перерисовки видео (кадры по A/V-часам).
                            start_video_timer();
                            ui.window().request_redraw();
                        }
                        Err(err) => {
                            tracing::error!(target: "app", error = %err, "не удалось открыть видео");
                            rollback_failed_open(
                                &ui,
                                &playlist,
                                &queue_rollback,
                                &scan_id,
                                &scan_pending,
                            );
                            *current_media.borrow_mut() = None;
                            *video_prefs.borrow_mut() = VideoPrefs::default();
                            refresh_settings_panel(&ui, &video_prefs.borrow());
                            fail_video(&player, &renderer, &ui, err);
                        }
                    }
                }
                None => {
                    ui.set_status_text("Неподдерживаемый формат файла".into());
                    renderer
                        .borrow_mut()
                        .set_media_mode(render::ActiveMediaMode::Empty);
                    *current_media.borrow_mut() = None;
                    *audio_info.borrow_mut() = None;
                }
            }
        })
    };

    let open_path = router::explicit_opener(image_generation.clone(), open_resolved.clone());
    // Install a replacement only after edit/export guards accept it. A
    // cancelled prompt keeps the old list and its exact cursor untouched.
    let adopt_queue: Rc<dyn Fn(Rc<router::Playlist>)> = {
        let queue = playlist.clone();
        let guard = can_leave.clone();
        let open = open_resolved.clone();
        let pending = playlist_pending.clone();
        let generation = playlist_generation.clone();
        let removed = removed_tracks.clone();
        let queue_rollback = image_queue_rollback.clone();
        let weak = ui.as_weak();
        Rc::new(move |list| {
            let Some(file) = list.current().cloned() else {
                return;
            };
            if !guard(LeaveImage::Queue(list.clone())) {
                return;
            }
            let mut list = Rc::unwrap_or_clone(list);
            list.set_repeat_mode(queue.borrow().repeat_mode());
            list.set_shuffle(queue.borrow().is_shuffle());
            generation.set(generation.get().wrapping_add(1));
            pending.set(false);
            removed.borrow_mut().clear();
            if weak.upgrade().is_some_and(|ui| ui.get_media_mode() != 0) {
                let expected = Some(list.items().to_vec());
                let mut rollback = queue_rollback.borrow_mut();
                if let Some((_, replaced)) = rollback.as_mut() {
                    *replaced = expected;
                } else {
                    *rollback = Some((queue.borrow().clone(), expected));
                }
            }
            *queue.borrow_mut() = list;
            open(file.path, Some(file.kind));
        })
    };
    let play_collection: collection::Play = {
        let adopt = adopt_queue.clone();
        let weak = ui.as_weak();
        Rc::new(move |paths, start| {
            if let Some(list) = collection::selection(paths, start, None) {
                adopt(Rc::new(list));
            } else if let Some(ui) = weak.upgrade() {
                ui.set_status_text("Выберите до 20 000 медиафайлов или один плейлист".into());
            }
        })
    };
    playlists::install(&ui, play_collection.clone());
    let open_files: Rc<dyn Fn(Vec<PathBuf>)> = {
        let open = open_path.clone();
        let play = play_collection.clone();
        Rc::new(move |mut paths| {
            if paths.len() > 1 {
                play(paths, 0);
            } else if let Some(path) = paths.pop() {
                open(path);
            }
        })
    };
    collection::install(
        &ui,
        playlist.clone(),
        playlist_pending.clone(),
        {
            let weak = ui.as_weak();
            let queue = playlist.clone();
            let thumbs = thumbs.clone();
            let metas = track_metas.clone();
            Rc::new(move || {
                let Some(ui) = weak.upgrade() else { return };
                if ui.get_filmstrip_open() {
                    sync_filmstrip(&ui, &queue, &thumbs);
                }
                if ui.get_audio_list_open() {
                    sync_audio_list(&ui, &queue, &metas);
                }
                if ui.get_batch_open() {
                    ui.invoke_batch_refresh();
                }
            })
        },
        {
            let slot = gapless_fence.clone();
            Rc::new(move || fence_gapless(&slot))
        },
    );

    // Смена трека плейлиста (Next/Prev/окончание трека). Изображения -
    // через кэш предзагрузки (мгновенно), аудио/видео - штатное открытие.
    let advance_track: Rc<dyn Fn(isize)> = {
        let can_leave = Rc::clone(&can_leave);
        let playlist = Rc::clone(&playlist);
        let open = Rc::clone(&open_resolved);
        let weak = ui.as_weak();
        let open_image = Rc::clone(&open_image);
        let queue_rollback = image_queue_rollback.clone();
        Rc::new(move |dir| {
            if !can_leave(LeaveImage::Track(dir)) {
                return;
            }
            let next = {
                let mut pl = playlist.borrow_mut();
                if pl.curated()
                    && queue_rollback.borrow().is_none()
                    && weak.upgrade().is_some_and(|ui| ui.get_media_mode() != 0)
                {
                    queue_rollback.replace(Some((pl.clone(), None)));
                }
                if weak.upgrade().is_some_and(|ui| ui.get_media_mode() == 2) {
                    pl.step_audio(dir).cloned()
                } else if dir >= 0 {
                    pl.next().cloned()
                } else {
                    pl.prev().cloned()
                }
            };
            if let Some(file) = next {
                match file.kind {
                    router::MediaKind::Image
                        if weak.upgrade().is_some_and(|u| u.get_has_image()) =>
                    {
                        open_image(file.path)
                    }
                    _ => open(file.path, Some(file.kind)),
                }
            }
        })
    };

    *advance_track_slot.borrow_mut() = Some(advance_track.clone());

    // Track selection belongs to demux and its packet channels. Prepare a
    // replacement off-thread while the original session continues playing.
    // The CLI opener slot is free after initial adoption and is joined by
    // finish_workers even if the window closes during a switch.
    let switching = Rc::new(slint::Timer::default());
    let export = export_ui::install(
        &ui,
        player.clone(),
        video_prefs.clone(),
        video_history.clone(),
        switching.clone(),
        video_trim.clone(),
    );
    let reopen_video: Rc<dyn Fn()> = {
        let toast = show_toast.clone();
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let prefs = Rc::clone(&video_prefs);
        let history = Rc::clone(&video_history);
        let video_trim = Rc::clone(&video_trim);
        let start = Rc::clone(&start_video_timer);
        let weak = ui.as_weak();
        let timer = switching;
        let next = Rc::new(RefCell::new(None::<TrackChange>));
        let active = Rc::new(RefCell::new(None::<TrackChange>));
        Rc::new(move || {
            let Some(source) = player.borrow().video_session().map(|s| s.serial.clone()) else {
                return;
            };
            next.replace(Some(TrackChange {
                source,
                prefs: prefs.borrow().clone(),
            }));
            if timer.running() {
                return;
            }
            let tick = Rc::downgrade(&timer);
            let player = player.clone();
            let renderer = renderer.clone();
            let prefs = prefs.clone();
            let history = history.clone();
            let video_trim = video_trim.clone();
            let start = start.clone();
            let weak = weak.clone();
            let next = next.clone();
            let active = active.clone();
            let opener = early_video.clone();
            let toast = toast.clone();
            let poll_switch = move || {
                let Some(ui) = weak.upgrade() else { return };
                let reject = |msg: String| {
                    if let Some(session) = player.borrow().video_session() {
                        let info = &session.info;
                        let mut prefs = prefs.borrow_mut();
                        prefs.audio = Some(info.audio_index);
                        prefs.sub = match (&info.external_name, info.sub_index) {
                            (Some(name), _) => SubSelection::External(name.clone()),
                            (_, Some(i)) => SubSelection::Container(i),
                            _ => SubSelection::Off,
                        };
                        refresh_settings_panel(&ui, &prefs);
                    }
                    ui.set_status_text(format!("Дорожка: {msg}").into());
                };
                let current = |change: &TrackChange| {
                    player
                        .borrow()
                        .video_session()
                        .is_some_and(|s| Arc::ptr_eq(&s.serial, &change.source))
                };
                if opener.borrow().as_ref().is_some_and(|h| !h.is_finished()) {
                    return;
                }
                if let Some(handle) = opener.take() {
                    let result = handle
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Ошибка потока открытия")));
                    if let Some(change) = active
                        .take()
                        .filter(|c| current(c) && next.borrow().is_none())
                    {
                        let Some(path) = change.prefs.path else {
                            return;
                        };
                        let pos = player.borrow().position_us().unwrap_or(0);
                        let paused = !ui.get_playing();
                        match result {
                            Ok(session) => {
                                let original = player
                                    .borrow()
                                    .video_session()
                                    .and_then(|v| v.info.source_version);
                                if original.is_some() && original != session.info.source_version {
                                    reject("Файл изменился. Откройте его заново.".into());
                                    return;
                                }
                                let result = player.borrow_mut().adopt_video(session);
                                let info = match result {
                                    Ok(info) => info,
                                    Err(err) => {
                                        fail_video(&player, &renderer, &ui, err);
                                        return;
                                    }
                                };
                                video_trim.borrow_mut().reset_for_source(info.duration_us);
                                sync_video_trim(&ui, &video_trim.borrow());
                                let seek = player.borrow_mut().seek(pos);
                                if let Err(err) = seek {
                                    fail_video(&player, &renderer, &ui, err);
                                    return;
                                }
                                attach_video(
                                    &ui,
                                    &player.borrow(),
                                    &renderer,
                                    &prefs,
                                    &path,
                                    &info,
                                );
                                ui.set_has_audio(info.has_audio);
                                ui.set_subtitle_text(Default::default());
                                ui.set_position_sec(pos as f32 / 1e6);
                                ui.set_position_text(fmt_time(pos).into());
                                {
                                    let mut r = renderer.borrow_mut();
                                    let pass = r.video_pass_mut();
                                    pass.on_pause_changed(paused);
                                    pass.on_seek();
                                }
                                clear_video_minimap(&ui);
                                sync_video_edits(&ui, &renderer, &history);
                                tracing::info!(target: "video", pos, paused, audio = info.has_audio, stream = ?info.audio_index, sub = ?info.sub_index, "track switch");
                                ui.set_status_text(Default::default());
                                let track = |idx: Option<usize>| {
                                    idx.map_or_else(|| "—".to_owned(), |i| format!("#{i}"))
                                };
                                toast(&format!(
                                    "Аудио {} · Субтитры {}",
                                    track(info.audio_index),
                                    info.external_name
                                        .clone()
                                        .unwrap_or_else(|| track(info.sub_index))
                                ));
                                start();
                            }
                            Err(err) => reject(err.to_string()),
                        }
                    }
                }
                if let Some(change) = next.take().filter(current) {
                    let Some(path) = change.prefs.path.clone() else {
                        return;
                    };
                    let rate = player.borrow().sample_rate();
                    let opts = change.prefs.to_options();
                    match std::thread::Builder::new()
                        .name("video-track".into())
                        .spawn(move || media::video_dec::VideoSession::open(&path, rate, opts))
                    {
                        Ok(h) => {
                            opener.replace(Some(h));
                            active.replace(Some(change));
                            return;
                        }
                        Err(err) => reject(err.to_string()),
                    }
                }
                if let Some(t) = tick.upgrade() {
                    t.stop();
                }
            };
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(16),
                poll_switch,
            );
        })
    };

    // Окончание трека: авто-переключение с учётом RepeatMode и Shuffle.
    let track_ended: Rc<dyn Fn()> = {
        let gapless_fence = gapless_fence.clone();
        let can_leave = can_leave.clone();
        let profile = profile.clone();
        let start_video_timer = Rc::clone(&start_video_timer);
        let playlist = Rc::clone(&playlist);
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let ui = ui.as_weak();
        let open = Rc::clone(&open_resolved);
        let video_trim = Rc::clone(&video_trim);
        let queue_rollback = image_queue_rollback.clone();
        Rc::new(move || {
            fence_gapless(&gapless_fence);
            let Some(ui) = ui.upgrade() else { return };
            tracing::debug!(target: "app", items = playlist.borrow().len(), "трек закончился: авто-переключение");
            let trim_active = player.borrow().has_video() && video_trim.borrow().active();
            if effective_repeat(playlist.borrow().repeat_mode(), trim_active)
                == router::RepeatMode::Track
            {
                ui.set_position_sec(0.0);
                ui.set_position_text("0:00".into());
                ui.set_playing(true);
                let _ = player.borrow_mut().restart();
                if player.borrow().has_video() {
                    let mut renderer = renderer.borrow_mut();
                    renderer.video_pass_mut().on_seek();
                    renderer.video_pass_mut().on_sub_seek();
                    clear_video_minimap(&ui);
                    ui.window().request_redraw();
                }
                return;
            }
            // Keep both cursors on the current track when an operation
            // prevents opening the next one. Park at zero as at the end of a queue.
            // An automatic transition must not dismiss a form or change the
            // source behind a dialog. Explicit Play/Activate still works.
            let next_target = if !ui.get_source_dialog_open() && can_leave(LeaveImage::Track(1)) {
                let mut queue = playlist.borrow_mut();
                let before = queue.curated().then(|| queue.clone());
                let next = next_after_eof(&mut queue, trim_active);
                let stash_rollback = next.is_some() && queue_rollback.borrow().is_none();
                if stash_rollback && let Some(before) = before {
                    queue_rollback.replace(Some((before, None)));
                }
                next
            } else {
                None
            };
            match next_target {
                Some(file) => {
                    profile.checkpoint(None);
                    open(file.path, Some(file.kind));
                }
                None if player.borrow().has_video() => {
                    // No next item. Keep the session and its edits, parked at
                    // the start so Space replays even with unknown duration.
                    let mut player = player.borrow_mut();
                    player.pause();
                    ui.set_playing(false);
                    if let Err(error) = player.seek(0) {
                        ui.set_status_text(format!("Видео: {error}").into());
                        return;
                    }
                    drop(player);
                    {
                        let mut renderer = renderer.borrow_mut();
                        let pass = renderer.video_pass_mut();
                        pass.on_pause_changed(true);
                        pass.on_seek();
                        pass.on_sub_seek();
                        clear_video_minimap(&ui);
                    }
                    ui.set_subtitle_text(Default::default());
                    ui.set_position_sec(0.0);
                    ui.set_position_text("0:00".into());
                    start_video_timer();
                    ui.window().request_redraw();
                }
                None => {
                    player.borrow_mut().pause();
                    if let Err(e) = player.borrow_mut().seek(0) {
                        ui.set_status_text(e.to_string().into());
                    }
                    ui.set_playing(false);
                    ui.set_has_video(false);
                    ui.set_subtitle_text(String::new().into());
                    ui.set_position_sec(0.0);
                    ui.set_position_text("0:00".into());
                }
            }
        })
    };

    // Опрос плеера: события (Started/Ended/Error) + обновление таймлайна.
    // Таймер работает, пока трек играет; на паузе останавливается. Свойства
    // таймлайна обновляются только при видимом HUD (~12 Гц).
    let outputs = Rc::new(RefCell::new(Vec::<audio::output::OutputDevice>::new()));
    let audio_underruns_last = Rc::new(Cell::new(0u64));
    // One prepared occurrence. The worker/clock own commit atomicity; the
    // UI owns route identity and adopts exactly the committed session.
    let gapless_pending = Rc::new(RefCell::new(None::<(u64, router::GaplessNext)>));
    let gapless_attempted = Rc::new(RefCell::new(None::<(u64, u64, router::GaplessNext)>));
    let gapless_token = Rc::new(Cell::new(0_u64));
    let gapless_update: Rc<dyn Fn(bool)> = {
        let gapless_session = gapless_session.clone();
        let pending = gapless_pending.clone();
        let player = player.clone();
        let playlist = playlist.clone();
        let profile = profile.clone();
        let source = current_media.clone();
        let audio_info = audio_info.clone();
        let history = audio_edit_history.clone();
        let music_pending = music_pending.clone();
        let image_generation = image_generation.clone();
        let renderer = renderer.clone();
        let spawn_cover = spawn_cover_decode.clone();
        let weak = ui.as_weak();
        Rc::new(move |cancel| {
            if pending.borrow().is_none() {
                return;
            }
            let commit = if cancel {
                player.borrow_mut().cancel_gapless()
            } else {
                player.borrow_mut().poll_gapless()
            };
            if commit.is_none() {
                let owner_token = player.borrow().gapless_pending_token();
                if cancel
                    || pending
                        .borrow()
                        .as_ref()
                        .is_some_and(|(token, _)| Some(*token) != owner_token)
                {
                    pending.borrow_mut().take();
                }
                return;
            }
            let Some(commit) = commit else { return };
            let snapshot = pending.borrow_mut().take();
            let Some(ui) = weak.upgrade() else { return };
            let accepted = accept_gapless_route(
                &mut playlist.borrow_mut(),
                snapshot,
                commit.token,
                &commit.path,
            );
            if !accepted {
                // Inconsistent controller state must not keep playing a
                // successor under the old file identity.
                player.borrow_mut().stop();
                ui.set_playing(false);
                ui.set_has_audio(false);
                ui.set_media_mode(0);
                source.borrow_mut().take();
                audio_info.borrow_mut().take();
                ui.set_status_text("Очередь изменилась во время перехода.".into());
                return;
            }
            let player::AudioEvent::Started {
                duration_us,
                cover,
                info,
                ..
            } = commit.started
            else {
                return;
            };
            gapless_session.set(gapless_session.get().wrapping_add(1));
            profile.checkpoint(None);
            *history.borrow_mut() = Default::default();
            let duration = duration_us.unwrap_or(0);
            music_pending.set(false);
            *source.borrow_mut() = Some((commit.path.clone(), router::MediaKind::Audio));
            let title = commit
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Audio");
            ui.set_file_title(title.into());
            ui.set_track_title(info.title().unwrap_or(title).into());
            ui.set_audio_track_title(info.title().unwrap_or_default().into());
            ui.set_audio_artist(info.artist().unwrap_or_default().into());
            ui.set_audio_album(info.album().unwrap_or_default().into());
            ui.set_audio_year(info.year().unwrap_or_default().into());
            ui.set_audio_format_badge(info.format_badge().into());
            ui.set_duration_sec(duration as f32 / 1e6);
            ui.set_duration_text(fmt_time(duration).into());
            let position = player.borrow().position_us().unwrap_or(0);
            ui.set_position_sec(position as f32 / 1e6);
            ui.set_position_text(fmt_time(position).into());
            ui.set_status_text(Default::default());
            profile.opened(&ui, &commit.path, info.source_version, duration, false);
            *audio_info.borrow_mut() = Some(info);
            image_generation.fetch_add(1, Ordering::SeqCst);
            ui.set_audio_cover_zoomed(false);
            ui.set_audio_has_cover(false);
            ui.set_audio_cover(slint::Image::default());
            renderer.borrow_mut().clear_image();
            if let Some(cover) = cover {
                spawn_cover(cover);
            }
            audio::waveform::cancel_waveform();
            ui.set_audio_has_waveform(false);
            ui.set_audio_waveform_points(slint::ModelRc::new(slint::VecModel::default()));
            let target = ui.as_weak();
            audio::waveform::request_waveform(commit.path, 240, move |peaks, generation| {
                let target = target.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = target.upgrade()
                        && audio::waveform::is_current(generation)
                    {
                        let pts = peaks
                            .iter()
                            .map(|p| WaveformPoint {
                                min: p.min,
                                max: p.max,
                            })
                            .collect::<Vec<_>>();
                        ui.set_audio_waveform_points(slint::ModelRc::new(slint::VecModel::from(
                            pts,
                        )));
                        ui.set_audio_has_waveform(true);
                    }
                });
            });
            ui.global::<Collection>().invoke_project(0, false);
            ui.window().request_redraw();
            tracing::info!(target:"audio", token=commit.token, "gapless session adopted");
        })
    };
    {
        let update = gapless_update.clone();
        *gapless_fence.borrow_mut() = Some(Rc::new(move || update(true)));
    }
    let gapless_allowed: Rc<dyn Fn() -> bool> = {
        let ui = ui.as_weak();
        let profile = profile.clone();
        let pending_scan = playlist_pending.clone();
        let rollback = image_queue_rollback.clone();
        let music_pending = music_pending.clone();
        let file_busy = fs_busy.clone();
        let history = audio_edit_history.clone();
        let source = current_media.clone();
        let queue = playlist.clone();
        let audio_info = audio_info.clone();
        let loop_a = loop_a.clone();
        let loop_b = loop_b.clone();
        Rc::new(move || {
            let Some(ui) = ui.upgrade() else { return false };
            ui.get_media_mode() == 2
                && ui.get_playing()
                && !ui.get_transport_blocked()
                && !ui.get_info_open()
                && !ui.get_ctx_open()
                && !ui.get_audio_speed_open()
                && !ui.get_audio_eq_open()
                && !ui.get_audio_vol_open()
                && !ui.get_audio_list_open()
                && !ui.get_audio_cover_zoomed()
                && !pending_scan.get()
                && rollback.borrow().is_none()
                && !music_pending.get()
                && !file_busy.get()
                && !history.borrow().is_dirty()
                && loop_a.get().is_none()
                && loop_b.get().is_none()
                && audio_info.borrow().is_some()
                && profile.read().opening_level().is_none()
                && source.borrow().as_ref().is_some_and(|(path, kind)| {
                    *kind == router::MediaKind::Audio
                        && queue.borrow().current().is_some_and(|f| f.path == *path)
                })
        })
    };
    let audio_poll = {
        let gapless_attempted = gapless_attempted.clone();
        let gapless_session = gapless_session.clone();
        let gapless_update = gapless_update.clone();
        let gapless_allowed = gapless_allowed.clone();
        let gapless_pending = gapless_pending.clone();
        let gapless_token = gapless_token.clone();
        let profile = profile.clone();
        let file_busy = fs_busy.clone();
        let playlist_generation = playlist_generation.clone();
        let playlist_pending = playlist_pending.clone();
        let source = Rc::clone(&current_media);
        let removed = Rc::clone(&removed_tracks);
        let outputs = Rc::clone(&outputs);
        let video_trim = Rc::clone(&video_trim);
        let ui = ui.as_weak();
        let player = Rc::clone(&player);
        let timer = Rc::clone(&audio_timer);
        let track_ended = Rc::clone(&track_ended);
        let spawn_cover = Rc::clone(&spawn_cover_decode);
        let playlist = Rc::clone(&playlist);
        let underruns_last = Rc::clone(&audio_underruns_last);
        let audio_info = Rc::clone(&audio_info);
        let queue_rollback = image_queue_rollback.clone();
        let renderer = Rc::clone(&renderer);
        let audio_edit_history = Rc::clone(&audio_edit_history);
        let viz_processor = Rc::clone(&viz_processor);
        let track_metas = Rc::clone(&track_metas);
        let track_meta_in_flight = Rc::clone(&track_meta_in_flight);
        let track_meta_pending = Rc::clone(&track_meta_pending);
        let track_jobs = track_jobs_tx.clone();
        let start_aux = Rc::clone(&start_aux);
        move || {
            let Some(ui) = ui.upgrade() else { return };
            gapless_update(!gapless_allowed());

            if ui.get_media_mode() == 2 {
                let mut player = player.borrow_mut();
                let devices = player.poll_outputs();
                let change = player.poll_output();
                if devices.is_some() || change.is_some() {
                    if let Some(result) = devices {
                        match result {
                            Ok(list) => {
                                *outputs.borrow_mut() = list;
                                let mut labels: Vec<SharedString> = vec!["По умолчанию".into()];
                                labels.extend(
                                    outputs.borrow().iter().map(|d| d.name.as_str().into()),
                                );
                                ui.set_output_devices(slint::ModelRc::new(slint::VecModel::from(
                                    labels,
                                )));
                            }
                            Err(e) => ui.set_status_text(e.to_string().into()),
                        }
                    }
                    if let Some(result) = change {
                        match result {
                            Ok(message) => {
                                *audio_info.borrow_mut() = None;
                                *viz_processor.borrow_mut() = None;
                                ui.set_status_text(message.into());
                            }
                            Err(e) => {
                                if !player.output_available() {
                                    ui.set_playing(false);
                                }
                                ui.set_status_text(e.to_string().into());
                            }
                        }
                    }
                    ui.set_output_index(
                        outputs
                            .borrow()
                            .iter()
                            .position(|d| Some(d.id.as_str()) == player.selected_output())
                            .map_or(0, |idx| idx as i32 + 1),
                    );
                    ui.set_output_name(player.output_name().unwrap_or("—").into());
                }
            }

            // Готовые плейлисты из фонового скана (см. spawn_playlist_scan).
            while let Ok((id, mut pl)) = playlist_rx.try_recv() {
                if id != playlist_generation.get() {
                    continue;
                }
                playlist_pending.set(false);
                let old = playlist.borrow();
                for path in removed.borrow().iter() {
                    pl.remove(path);
                }
                pl.inherit_playback(&old);
                drop(old);
                gapless_update(true);
                *playlist.borrow_mut() = pl;
                ui.global::<Collection>().invoke_project(0, false);
                if ui.get_batch_open() {
                    ui.invoke_batch_refresh();
                }
                // Панель «Треки»: новый плейлист - мгновенная пересборка
                // (имена файлов) и заявки метаданных окна.
                if ui.get_audio_list_open() {
                    sync_audio_list(&ui, &playlist, &track_metas);
                    if request_track_meta(
                        &playlist,
                        &track_metas,
                        &track_meta_in_flight,
                        &track_meta_pending,
                        &track_jobs,
                    ) > 0
                    {
                        start_aux();
                    }
                }
            }
            if report_video_error(&player, &renderer, &ui) {
                video_trim.borrow_mut().reset_for_source(None);
                sync_video_trim(&ui, &video_trim.borrow());
                timer.stop();
                return;
            }
            // Decoder EOF can precede the last visible frame. An active
            // segment takes precedence over playlist repeat, even at EOF.
            {
                let p = player.borrow();
                if p.has_video()
                    && (!p.video_has_audio() || p.clock().is_some_and(|c| c.audio_ended()))
                    && p.video_ended()
                    && ui.get_playing()
                {
                    let duration = p.video_session().and_then(|s| s.info.duration_us);
                    let pos_us = p.position_us().unwrap_or(0);
                    if duration.is_none_or(|d| pos_us >= d)
                        && renderer.borrow().video_pass().playback_drained()
                        && video_trim.borrow().loop_target(pos_us).is_none()
                    {
                        drop(p);
                        ui.set_playing(false);
                        track_ended();
                        return;
                    }
                }
            }

            // События собираем под коротким borrow: обработка (track_ended →
            // advance → open_path) сама берёт player.borrow_mut() - RefCell
            // не должен быть занят.
            let events: Vec<player::AudioEvent> = player.borrow().events().collect();
            for ev in events {
                match ev {
                    player::AudioEvent::Started {
                        sample_rate,
                        channels,
                        duration_us,
                        cover,
                        info,
                    } => {
                        let dur = player
                            .borrow()
                            .video_session()
                            .and_then(|v| v.info.duration_us)
                            .or(duration_us)
                            .unwrap_or(0);
                        ui.set_duration_sec(dur as f32 / 1.0e6);
                        ui.set_duration_text(fmt_time(dur).into());

                        // Метаданные трека для карточки аудиоплеера
                        if let Some(title) = info.title() {
                            ui.set_audio_track_title(title.into());
                            ui.set_track_title(title.into());
                        } else {
                            ui.set_audio_track_title(String::new().into());
                        }
                        if let Some(artist) = info.artist() {
                            ui.set_audio_artist(artist.into());
                        } else {
                            ui.set_audio_artist(String::new().into());
                        }
                        if let Some(album) = info.album() {
                            ui.set_audio_album(album.into());
                        } else {
                            ui.set_audio_album(String::new().into());
                        }
                        if let Some(year) = info.year() {
                            ui.set_audio_year(year.into());
                        } else {
                            ui.set_audio_year(String::new().into());
                        }
                        ui.set_audio_format_badge(info.format_badge().into());

                        // Характеристики дорожки - панель «ⓘ» (аудио и
                        // аудиодорожка видео-контейнера).
                        if ui.get_media_mode() == 2 {
                            if music_pending.get() {
                                queue_rollback.borrow_mut().take();
                            }
                            player.borrow_mut().music_version = info.source_version;
                            if music_pending.replace(false)
                                && let Some((path, router::MediaKind::Audio)) =
                                    source.borrow().clone()
                            {
                                let initial = player.borrow().at_initial_generation();
                                profile.opened(&ui, &path, info.source_version, dur, initial);
                                if ui.get_playing() {
                                    player.borrow_mut().resume();
                                }
                            }
                        }
                        *audio_info.borrow_mut() = Some(info);
                        let output_rate = player.borrow().sample_rate();
                        if ui.get_audio_viz_open()
                            && let Some(consumer) = player.borrow_mut().take_viz_consumer()
                        {
                            *viz_processor.borrow_mut() = Some(
                                audio::visualizer::VisualizerProcessor::new(consumer, output_rate),
                            );
                        }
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
                        } else {
                            ui.set_audio_has_cover(false);
                            ui.set_audio_cover(slint::Image::default());
                            renderer.borrow_mut().clear_image();
                        }
                    }
                    player::AudioEvent::OpenFailed(msg) => {
                        if music_pending.replace(false) {
                            rollback_failed_open(
                                &ui,
                                &playlist,
                                &queue_rollback,
                                &playlist_generation,
                                &playlist_pending,
                            );
                        }
                        player.borrow_mut().stop();
                        audio::waveform::cancel_waveform();
                        ui.set_playing(false);
                        ui.set_has_audio(false);
                        ui.set_media_mode(0);
                        ui.set_file_title(Default::default());
                        ui.set_track_title(Default::default());
                        ui.set_status_text(format!("Аудио: {msg}").into());
                        *source.borrow_mut() = None;
                        timer.stop();
                        return;
                    }
                    player::AudioEvent::Error(msg) => {
                        player.borrow_mut().pause();
                        renderer
                            .borrow_mut()
                            .video_pass_mut()
                            .on_pause_changed(true);
                        ui.set_status_text(format!("Аудио: {msg}").into());
                        ui.set_playing(false);
                    }
                    player::AudioEvent::Ended if player.borrow().has_video() => {}
                    player::AudioEvent::Ended if player.borrow().dsp_params().selection_only() => {
                        let start = audio_edit_history.borrow().current().trim_start_sec;
                        let _ = player.borrow_mut().seek((start * 1.0e6) as u64);
                    }
                    player::AudioEvent::Ended
                        if file_busy.get()
                            || playlist_pending.get()
                            || audio_edit_history.borrow().is_dirty()
                            || ui.get_audio_export_exporting()
                            || ui.get_audio_tags_open() =>
                    {
                        player.borrow_mut().pause();
                        ui.set_playing(false);
                        let _ = player.borrow_mut().seek(0);
                        ui.set_position_sec(0.0);
                        ui.set_position_text("0:00".into());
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

            let generation_for_gapless = player.borrow().clock().map(|c| c.generation());
            if gapless_allowed()
                && gapless_pending.borrow().is_none()
                && let Some(next) = playlist.borrow().peek_gapless_next()
                && !profile.may_resume(&next.file.path)
                && let Some(generation) = generation_for_gapless
            {
                let key = (gapless_session.get(), generation, next.clone());
                let not_attempted = gapless_attempted.borrow().as_ref() != Some(&key);
                if not_attempted
                    && let Some(token) = gapless_token
                        .get()
                        .checked_add(1)
                        .filter(|n| *n <= u64::MAX >> 1)
                {
                    gapless_attempted.replace(Some(key));
                    gapless_token.set(token);
                    if player.borrow_mut().prepare_gapless(&next.file.path, token) {
                        gapless_pending.replace(Some((token, next)));
                    }
                }
            }
            ui.invoke_transport_refresh(false);
            if ui.get_playing() {
                profile.sample(|| player.borrow().position_us());
            }
            // Таймлайн - только когда HUD видим и трек играет.
            if ui.get_playing()
                && !ui.get_has_video()
                && ui.get_hud_visible()
                && let Some(us) = player.borrow().position_us()
            {
                ui.set_position_sec(us as f32 / 1.0e6);
                ui.set_position_text(fmt_time(us).into());
            } else if !ui.get_playing()
                && (ui.get_media_mode() != 2
                    || (!player.borrow().output_pending()
                        && audio_info.borrow().is_some()
                        && !playlist_pending.get()))
            {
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

    // Запуск таймера спектроанализатора аудио (30 fps при воспроизведении;
    // плавно затухает в 0 при паузе, затем таймер останавливается - 0% CPU).
    let start_viz_timer: Rc<dyn Fn()> = {
        let timer = Rc::clone(&viz_timer);
        let player = Rc::clone(&player);
        let viz_proc = Rc::clone(&viz_processor);
        let weak = ui.as_weak();
        Rc::new(move || {
            let weak = weak.clone();
            let player = Rc::clone(&player);
            let viz_proc = Rc::clone(&viz_proc);
            let timer_cb = Rc::clone(&timer);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(33),
                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if !ui.get_audio_viz_open() || ui.get_media_mode() != 2 {
                        timer_cb.stop();
                        return;
                    }
                    let consumer_opt = if viz_proc.borrow().is_none() {
                        player.borrow_mut().take_viz_consumer()
                    } else {
                        None
                    };
                    if let Some(consumer) = consumer_opt {
                        let sr = player.borrow().sample_rate();
                        *viz_proc.borrow_mut() =
                            Some(audio::visualizer::VisualizerProcessor::new(consumer, sr));
                    }
                    let is_paused = !ui.get_playing();
                    let mut proc_ref = viz_proc.borrow_mut();
                    if let Some(proc) = proc_ref.as_mut() {
                        let (still_active, levels) = proc.update(is_paused);
                        let levels_vec: Vec<f32> = levels.to_vec();
                        ui.set_audio_viz_bands(slint::ModelRc::new(slint::VecModel::from(
                            levels_vec,
                        )));
                        if is_paused && !still_active {
                            // Инвариант энергосбережения: 0% CPU на паузе!
                            timer_cb.stop();
                        }
                    }
                },
            );
        })
    };
    *start_viz_slot.borrow_mut() = Some(Rc::clone(&start_viz_timer));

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
        let open = Rc::clone(&open_resolved);
        let player = Rc::clone(&player);
        let audio_info = Rc::clone(&audio_info);
        let gps_slot = Rc::clone(&gps_slot);
        let prefetch_cache = Arc::clone(&prefetch_cache);
        let show_toast = Rc::clone(&show_toast);
        let track_metas = Rc::clone(&track_metas);
        let track_meta_pending = Rc::clone(&track_meta_pending);
        let track_meta_in_flight = Rc::clone(&track_meta_in_flight);
        let track_res_rx = track_res_rx.clone();
        let tag_source = Rc::clone(&tag_source);
        let aux_poll: Rc<dyn Fn()> = Rc::new(move || {
            let Some(ui) = ui.upgrade() else { return };
            let mut filmstrip_dirty = false;

            // Готовые миниатюры: убрать из «в полёте», положить в кэш.
            while let Ok((path, res)) = thumb_rx.try_recv() {
                thumb_pending.set(thumb_pending.get().saturating_sub(1));
                if thumb_in_flight.borrow_mut().remove(&path)
                    && let Some(t) = res
                {
                    let pixels = Arc::new(render::image_edit::Pixels::U8(t.rgba.clone()));
                    let img = slint::Image::from_rgba8(
                        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                            &t.rgba, t.width, t.height,
                        ),
                    );
                    if thumbs.borrow().len() >= 192 {
                        let pl = playlist.borrow();
                        let near: HashSet<_> = pl
                            .items()
                            .iter()
                            .skip(pl.position().saturating_sub(40))
                            .take(81)
                            .map(|m| &m.path)
                            .collect();
                        thumbs.borrow_mut().retain(|p, _| near.contains(p));
                    }
                    thumbs.borrow_mut().insert(
                        path,
                        CachedThumb {
                            image: img,
                            width: t.width,
                            height: t.height,
                            pixels,
                        },
                    );
                    filmstrip_dirty = true;
                }
            }

            // Готовые метаданные панели «Треки»: кэш + пересборка модели.
            let mut tracklist_dirty = false;
            while let Ok((path, res)) = track_res_rx.try_recv() {
                track_meta_pending.set(track_meta_pending.get().saturating_sub(1));
                track_meta_in_flight.borrow_mut().remove(&path);
                if let Some(meta) = res {
                    track_metas.borrow_mut().insert(path, meta);
                    tracklist_dirty = true;
                }
            }
            if tracklist_dirty && ui.get_audio_list_open() {
                sync_audio_list(&ui, &playlist, &track_metas);
            }
            // События файловых операций.
            while let Ok(ev) = fs_rx.try_recv() {
                fs_busy.set(false);
                match ev {
                    FsEvent::Tags {
                        path,
                        saved,
                        result,
                    } => {
                        if !current_media
                            .borrow()
                            .as_ref()
                            .is_some_and(|(p, _)| *p == path)
                        {
                            continue;
                        }
                        if saved {
                            match result {
                                Ok(tags) => {
                                    ui.set_audio_tags_open(false);
                                    show_toast("Теги успешно сохранены");
                                    ui.set_audio_track_title(tags.title.as_str().into());
                                    ui.set_track_title(if tags.title.is_empty() {
                                        ui.get_file_title()
                                    } else {
                                        tags.title.as_str().into()
                                    });
                                    ui.set_audio_artist(tags.artist.as_str().into());
                                    ui.set_audio_album(tags.album.as_str().into());
                                    ui.set_audio_year(tags.year.as_str().into());
                                    if let Some(info) = audio_info.borrow_mut().as_mut() {
                                        info.source_version = tags.version;
                                        player.borrow_mut().music_version = tags.version;
                                        for (keys, value) in [
                                            (&["Название", "Title"][..], &tags.title),
                                            (&["Исполнитель", "Artist"][..], &tags.artist),
                                            (&["Альбом", "Album"][..], &tags.album),
                                            (&["Год", "Date", "Year"][..], &tags.year),
                                        ] {
                                            info.tags.retain(|(key, _)| {
                                                !keys.iter().any(|k| key.eq_ignore_ascii_case(k))
                                            });
                                            if !value.is_empty() {
                                                info.tags.push((keys[0].into(), value.clone()));
                                            }
                                        }
                                    }
                                    let mut meta = track_metas
                                        .borrow()
                                        .get(&path)
                                        .cloned()
                                        .unwrap_or_default();
                                    meta.title.clone_from(&tags.title);
                                    meta.artist.clone_from(&tags.artist);
                                    track_metas.borrow_mut().insert(path, meta);
                                    sync_audio_list(&ui, &playlist, &track_metas);
                                    refresh_info_panel(
                                        &ui,
                                        &renderer,
                                        &player,
                                        &current_media,
                                        &audio_info,
                                        &gps_slot,
                                    );
                                }
                                Err(e) => {
                                    show_toast(&format!("Ошибка сохранения тегов: {e}"));
                                }
                            }
                        } else {
                            match result {
                                Ok(tags) => {
                                    if let Some(expected) = player.borrow().music_version
                                        && tags.version != Some(expected)
                                    {
                                        show_toast("Аудиофайл изменился. Откройте его заново");
                                        continue;
                                    }
                                    *tag_source.borrow_mut() = Some((path.clone(), tags.version));
                                    ui.set_audio_tags_title(tags.title.as_str().into());
                                    ui.set_audio_tags_artist(tags.artist.as_str().into());
                                    ui.set_audio_tags_album(tags.album.as_str().into());
                                    ui.set_audio_tags_album_artist(
                                        tags.album_artist.as_str().into(),
                                    );
                                    ui.set_audio_tags_year(tags.year.as_str().into());
                                    ui.set_audio_tags_track(tags.track_number.as_str().into());
                                    ui.set_audio_tags_genre(tags.genre.as_str().into());
                                    ui.set_audio_tags_disc(tags.disc_number.as_str().into());
                                    ui.set_audio_tags_comment(tags.comment.as_str().into());
                                    ui.set_audio_tags_open(true);
                                }
                                Err(e) => {
                                    show_toast(&format!("Не удалось прочитать теги: {e}"));
                                }
                            }
                        }
                    }
                    FsEvent::Trashed { old, result } => {
                        prefetch_cache.invalidate(&old);
                        thumb_in_flight.borrow_mut().remove(&old);
                        thumbs.borrow_mut().remove(&old);
                        match result {
                            Ok(_) => {
                                ui.invoke_animation_source(false);
                                editor.borrow_mut().reset_for_new_file();
                                renderer.borrow_mut().clear_image();
                                let next = playlist.borrow_mut().remove(&old).cloned();
                                show_toast("Перемещено в корзину");
                                filmstrip_dirty = true;
                                match next {
                                    // Показать следующее фото (или аудио/видео).
                                    Some(f) => match f.kind {
                                        router::MediaKind::Image => open_image(f.path),
                                        _ => open(f.path, Some(f.kind)),
                                    },
                                    None => {
                                        // Файл был последним: пустой экран.
                                        ui.set_has_image(false);
                                        ui.set_media_mode(0);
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
                                prefetch_cache.invalidate(&new);
                                thumb_in_flight.borrow_mut().remove(&old);
                                thumb_in_flight.borrow_mut().remove(&new);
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
                            ui.set_batch_done(
                                p.done.load(std::sync::atomic::Ordering::Relaxed) as i32
                            );
                        }
                    }
                    batch::BatchEvent::Finished {
                        ok,
                        failed,
                        cancelled,
                    } => {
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
                        if let Some(error) = batch_progress
                            .borrow()
                            .as_ref()
                            .and_then(|p| p.first_error.get())
                        {
                            ui.set_status_text(error.as_str().into());
                        }
                        *batch_progress.borrow_mut() = None;
                    }
                }
            }

            if filmstrip_dirty {
                sync_filmstrip(&ui, &playlist, &thumbs);
            }
            // Статика: фоновых задач нет - таймер не нужен.
            if thumb_pending.get() == 0
                && track_meta_pending.get() == 0
                && !fs_busy.get()
                && !batch_busy.get()
            {
                aux_timer.stop();
            }
        });
        *aux_poll_slot.borrow_mut() = Some(aux_poll);
    }

    {
        let open = open_files.clone();
        ui.on_open_file(move || open(pick_files()));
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
    {
        let close = profile.clone();
        let guard = Rc::clone(&can_leave);
        ui.on_close_requested(move || {
            if guard(LeaveImage::Close) {
                close.capture();
                let _ = slint::quit_event_loop();
            }
        });
        let close = profile.clone();
        let guard = Rc::clone(&can_leave);
        ui.window().on_close_requested(move || {
            if guard(LeaveImage::Close) {
                close.capture();
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        });
        let weak = ui.as_weak();
        let open = Rc::clone(&open_resolved);
        let nav = Rc::clone(&nav_image);
        let advance = Rc::clone(&advance_track);
        ui.on_unsaved_choice(move |choice| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(action) = pending_leave.borrow_mut().take() else {
                return;
            };
            ui.set_unsaved_open(false);
            tracing::info!(target:"app", choice, "unsaved image decision");
            match choice {
                1 if ui.get_media_mode() == 2 => ui.invoke_audio_edit_open_export(),
                1 => ui.invoke_save_requested(),
                2 => {
                    discarding.set(true);
                    match action {
                        LeaveImage::Open(p, kind) => open(p, Some(kind)),
                        LeaveImage::Step(d) => nav(d),
                        LeaveImage::Track(d) => advance(d),
                        LeaveImage::Pick(i, p) => ui
                            .global::<Collection>()
                            .invoke_activate(i as i32, p.to_string_lossy().as_ref().into()),
                        LeaveImage::Queue(list) => adopt_queue(list),
                        LeaveImage::Delete => ui.invoke_delete_file(),
                        LeaveImage::TiffPage(step) => ui.invoke_tiff_page_step(step),
                        LeaveImage::Close => ui.invoke_close_requested(),
                        #[cfg(windows)]
                        LeaveImage::Restart => ui.global::<Options>().invoke_restart_verified(),
                    }
                    discarding.set(false);
                }
                _ => {}
            }
        });
    }
    {
        let weak = ui.as_weak();
        let profile = profile.clone();
        ui.on_no_frame_changed(move |no_frame| {
            profile.change(|p| p.frameless = no_frame);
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
            editor
                .borrow_mut()
                .on_color_panel_toggled(ui.get_color_open());
        });
    }
    {
        // Слайдеры коррекции: единая таблица полей 0..12 (12 - поворот).
        let editor = Rc::clone(&editor);
        ui.on_color_changed(move |field, v| {
            editor
                .borrow_mut()
                .set_color_field(field, v.clamp(0.0, 1.0));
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
            editor
                .borrow_mut()
                .set_color_value_text(field, text.as_ref());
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
    image_preferences::install(&ui, &profile, &editor);
    image_preferences::restore(&ui, &profile, &editor);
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
            editor
                .borrow_mut()
                .set_zoom_percent(text.trim().parse().unwrap_or(100.0));
        });
    }

    // ---- Управление плеером ----
    {
        let player = Rc::clone(&player);
        let timer = Rc::clone(&audio_timer);
        let video_timer = Rc::clone(&video_timer);
        let start_audio_poll = Rc::clone(&start_audio_poll);
        let start_viz_timer = Rc::clone(&start_viz_timer);
        let start_video_timer = Rc::clone(&start_video_timer);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        let profile = profile.clone();
        let gapless_before_toggle_play = gapless_fence.clone();
        ui.on_toggle_play(move || {
            fence_gapless(&gapless_before_toggle_play);
            let Some(ui) = weak.upgrade() else { return };
            let mut player = player.borrow_mut();
            if !player.has_video() && ui.get_media_mode() != 2 {
                return;
            }
            if ui.get_playing() {
                player.pause();
                // После остановки таймеров HUD может открыться уже на паузе.
                if let Some(us) = player.position_us() {
                    ui.set_position_sec(us as f32 / 1.0e6);
                    ui.set_position_text(fmt_time(us).into());
                }
                ui.set_playing(false);
                if player.has_video() {
                    timer.stop();
                } // Music may still have an opener or output request in flight.
                // Видео: перерисовки на паузе не запрашиваются (сон);
                // VideoPass отличает нарочитую паузу от гейта старта
                // (снятие гейта не расталкивает паузу пользователя).
                if player.has_video() {
                    renderer
                        .borrow_mut()
                        .video_pass_mut()
                        .on_pause_changed(true);
                    // A seek already in flight must still finish after Pause.
                    if renderer
                        .borrow_mut()
                        .video_pass_mut()
                        .redraw_delay()
                        .is_none()
                    {
                        video_timer.stop();
                    }
                }
            } else {
                // Трек на конце - начать с нуля.
                let dur_us = (ui.get_duration_sec() * 1.0e6) as u64;
                let pos = player.position_us().unwrap_or(0);
                let step = renderer.borrow().video_pass().step_resume_pts();
                if let Some(pts) = step.filter(|_| player.has_video()) {
                    // The search generation buffered PCM at its preroll point.
                    // Invalidate it before CPAL can consume a sample.
                    if let Err(err) = player.seek(pts) {
                        ui.set_status_text(format!("Видео: {err}").into());
                        return;
                    }
                    let mut renderer = renderer.borrow_mut();
                    renderer.video_pass_mut().on_seek();
                    renderer.video_pass_mut().on_sub_seek();
                    clear_video_minimap(&ui);
                } else if !player.has_video()
                    && dur_us > 0
                    && pos >= dur_us
                    && !player.dsp_params().selection_only()
                {
                    let _ = player.seek(0);
                    ui.set_position_sec(0.0);
                    ui.set_position_text("0:00".into());
                }
                profile.release_position();
                player.resume();
                ui.set_playing(true);
                start_audio_poll();
                if ui.get_audio_viz_open() {
                    start_viz_timer();
                }
                if player.has_video() {
                    renderer
                        .borrow_mut()
                        .video_pass_mut()
                        .on_pause_changed(false);
                    start_video_timer();
                    ui.window().request_redraw();
                }
            }
        });
    }
    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_chapter_seek(move |index, direction| {
            let Some(ui) = weak.upgrade() else { return };
            let player = player.borrow();
            let Some(session) = player.video_session() else {
                return;
            };
            let chapters = &session.info.chapters;
            let position = player.position_us().unwrap_or(0);
            let next = chapters.partition_point(|c| c.start_us <= position.saturating_add(1000));
            let row = match direction {
                -1 => next.saturating_sub(2),
                1 => next,
                _ => index as usize,
            };
            let Some(chapter) = chapters.get(row) else {
                return;
            };
            let target = chapter.start_us;
            drop(player);
            tracing::info!(target:"video", row, target, "chapter seek");
            ui.invoke_seek_to(target as f32 / 1e6);
        });
    }
    {
        let advance = Rc::clone(&advance_track);
        let queue = playlist.clone();
        let weak = ui.as_weak();
        let folder_step = advance_track.clone();
        ui.on_step_folder(move |dir| {
            if !weak.upgrade().is_some_and(|ui| ui.get_media_mode() == 2) {
                folder_step(dir as isize);
                return;
            }
            let (index, target) = {
                let queue = queue.borrow();
                if queue.is_empty() {
                    return;
                }
                let index =
                    (queue.position() as isize + dir as isize).rem_euclid(queue.len() as isize);
                (index, queue.items()[index as usize].clone())
            };
            if let Some(ui) = weak.upgrade() {
                ui.global::<Collection>()
                    .invoke_activate(index as i32, target.path.to_string_lossy().as_ref().into());
            }
        });
        ui.on_next_track(move || advance(1));
        let advance = Rc::clone(&advance_track);
        ui.on_prev_track(move || advance(-1));
    }
    {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        let start_video_timer = Rc::clone(&start_video_timer);
        // Скрытый HUD не обновляет position-sec. Для относительной перемотки
        // читаем часы по нажатию клавиши, в том числе на паузе.
        ui.on_playback_position({
            let player = Rc::clone(&player);
            move || player.borrow().position_us().unwrap_or(0) as f32 / 1.0e6
        });
        let profile = profile.clone();
        let gapless_before_seek_to = gapless_fence.clone();
        ui.on_seek_to(move |sec| {
            fence_gapless(&gapless_before_seek_to);
            let Some(ui) = weak.upgrade() else { return };
            // Не перематывать ЗА конец потока: клик по таймлайну у самой
            // границы (и Right-arrow до упора) давал pos_us > duration_us -
            // av_seek_frame/symphonia ругались в консоль и сыпали warn'ы
            // декодера. Точная граница = последняя микросекунда потока.
            let dur_us = player
                .borrow()
                .video_session()
                .and_then(|session| session.info.duration_us)
                .unwrap_or_else(|| (f64::from(ui.get_duration_sec()) * 1.0e6).round() as u64);
            let us = seek_target_us(sec, dur_us);
            if let Err(error) = player.borrow_mut().seek(us) {
                ui.set_status_text(format!("Ошибка перемотки: {error}").into());
                return;
            }
            profile.release_position();
            // Видео: сброс локальных Instant-часов (кадры нового поколения),
            // пересборка трека субтитров (дубли перемотанного диапазона).
            renderer.borrow_mut().video_pass_mut().on_seek();
            renderer.borrow_mut().video_pass_mut().on_sub_seek();
            clear_video_minimap(&ui);
            if player.borrow().has_video() {
                start_video_timer();
            }
            ui.set_position_sec(us as f32 / 1.0e6);
            ui.set_position_text(fmt_time(us).into());
            ui.window().request_redraw();
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let profile = profile.clone();
        let levels = player.clone();
        let target = ui.as_weak();
        ui.on_adjust_volume(move |delta| {
            if let Some(ui) = target.upgrade() {
                let v = levels.borrow().volume();
                ui.invoke_set_volume(v + delta);
            }
        });
        let gapless_before_set_volume = gapless_fence.clone();
        ui.on_set_volume(move |v| {
            fence_gapless(&gapless_before_set_volume);
            let Some(ui) = weak.upgrade() else { return };
            let v = v.clamp(0.0, 1.0);
            player.borrow().set_volume(v);
            ui.set_volume(v);
            profile.change(|p| p.volume = v);
            if v > 0.0 && player.borrow().muted() {
                player.borrow().set_muted(false);
                ui.set_muted(false);
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let gapless_before_toggle_mute = gapless_fence.clone();
        ui.on_toggle_mute(move || {
            fence_gapless(&gapless_before_toggle_mute);
            let Some(ui) = weak.upgrade() else { return };
            let muted = !player.borrow().muted();
            player.borrow().set_muted(muted);
            ui.set_muted(muted);
        });
    }

    // ---- Панель инструментов аудио (AudioToolbar) ----
    {
        let playlist = Rc::clone(&playlist);
        let weak = ui.as_weak();
        let profile = profile.clone();
        let video_trim = Rc::clone(&video_trim);
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let start = Rc::clone(&start_video_timer);
        let gapless_before_audio_toggle_repeat = gapless_fence.clone();
        ui.on_audio_toggle_repeat(move || {
            fence_gapless(&gapless_before_audio_toggle_repeat);
            let Some(ui) = weak.upgrade() else { return };
            if player.borrow().has_video() && video_trim.borrow().active() {
                let target = {
                    let mut trim = video_trim.borrow_mut();
                    let enable = !trim.loop_enabled();
                    trim.set_loop_enabled(enable);
                    trim.outside_loop_target(player.borrow().position_us().unwrap_or(0))
                };
                sync_video_trim(&ui, &video_trim.borrow());
                if let Some(target) = target {
                    seek_video_trim(&ui, &video_trim, &renderer, &player, target);
                    start();
                }
                return;
            }
            let next_mode = playlist.borrow().repeat_mode().next();
            playlist.borrow_mut().set_repeat_mode(next_mode);
            let mode_int = match next_mode {
                router::RepeatMode::Off => 0,
                router::RepeatMode::Track => 1,
                router::RepeatMode::All => 2,
            };
            ui.set_audio_repeat_mode(mode_int);
            profile.change(|p| p.repeat = mode_int as u8);
        });
    }
    {
        let playlist = Rc::clone(&playlist);
        let weak = ui.as_weak();
        let profile = profile.clone();
        let gapless_before_audio_toggle_shuffle = gapless_fence.clone();
        ui.on_audio_toggle_shuffle(move || {
            fence_gapless(&gapless_before_audio_toggle_shuffle);
            let Some(ui) = weak.upgrade() else { return };
            let cur = playlist.borrow().is_shuffle();
            let next = !cur;
            playlist.borrow_mut().set_shuffle(next);
            ui.set_audio_shuffle(next);
            profile.change(|p| p.shuffle = next);
        });
    }
    {
        let loop_a = Rc::clone(&loop_a);
        let loop_b = Rc::clone(&loop_b);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let gapless_before_audio_set_point_a = gapless_fence.clone();
        ui.on_audio_set_point_a(move || {
            fence_gapless(&gapless_before_audio_set_point_a);
            let Some(ui) = weak.upgrade() else { return };
            if player.borrow().dsp_params().selection_only() {
                return;
            }
            if loop_a.get().is_some() && loop_b.get().is_none() {
                loop_a.set(None);
                ui.set_audio_has_loop_a(false);
                ui.set_audio_loop_a_sec(0.0);
                ui.set_audio_loop_a_text("".into());
            } else {
                let us = player.borrow().position_us().unwrap_or(0);
                let pos_sec = us as f32 / 1.0e6;
                loop_a.set(Some(us));
                ui.set_audio_has_loop_a(true);
                ui.set_audio_loop_a_sec(pos_sec);
                ui.set_audio_loop_a_text(fmt_time(us).into());
            }
            let a_us = loop_a.get();
            let b_us = loop_b.get();
            // Video loops must seek the demuxer and the audio clock together.
            if !player.borrow().has_video() {
                player.borrow().set_loop(a_us, b_us);
            }
        });
    }
    {
        let loop_a = Rc::clone(&loop_a);
        let loop_b = Rc::clone(&loop_b);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let gapless_before_audio_set_point_b = gapless_fence.clone();
        ui.on_audio_set_point_b(move || {
            fence_gapless(&gapless_before_audio_set_point_b);
            let Some(ui) = weak.upgrade() else { return };
            if player.borrow().dsp_params().selection_only() {
                return;
            }
            if loop_b.get().is_some() && loop_a.get().is_none() {
                loop_b.set(None);
                ui.set_audio_has_loop_b(false);
                ui.set_audio_loop_b_sec(0.0);
                ui.set_audio_loop_b_text("".into());
            } else {
                let us = player.borrow().position_us().unwrap_or(0);
                let pos_sec = us as f32 / 1.0e6;
                loop_b.set(Some(us));
                ui.set_audio_has_loop_b(true);
                ui.set_audio_loop_b_sec(pos_sec);
                ui.set_audio_loop_b_text(fmt_time(us).into());
            }
            let a_us = loop_a.get();
            let b_us = loop_b.get();
            // Video loops must seek the demuxer and the audio clock together.
            if !player.borrow().has_video() {
                player.borrow().set_loop(a_us, b_us);
            }
        });
    }
    {
        let loop_a = Rc::clone(&loop_a);
        let loop_b = Rc::clone(&loop_b);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let gapless_before_audio_reset_loop = gapless_fence.clone();
        ui.on_audio_reset_loop(move || {
            fence_gapless(&gapless_before_audio_reset_loop);
            let Some(ui) = weak.upgrade() else { return };
            loop_a.set(None);
            loop_b.set(None);
            ui.set_audio_has_loop_a(false);
            ui.set_audio_has_loop_b(false);
            ui.set_audio_loop_a_sec(0.0);
            ui.set_audio_loop_b_sec(0.0);
            ui.set_audio_loop_a_text("".into());
            ui.set_audio_loop_b_text("".into());
            if !player.borrow().dsp_params().selection_only() {
                player.borrow().set_loop(None, None);
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        // A single DSP and clock survive a mode switch. Both popovers
        // must always reflect the rate the player accepted.
        let profile = profile.clone();
        let gapless_before_change_speed = gapless_fence.clone();
        let change_speed = move |requested: f32| {
            fence_gapless(&gapless_before_change_speed);
            let Some(ui) = weak.upgrade() else { return };
            let player = player.borrow();
            set_speed(&ui, &player, requested);
            profile.change(|p| p.speed = player.speed());
        };
        ui.on_audio_set_speed(change_speed.clone());
        ui.on_video_set_speed(change_speed);
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let gapless_before_change_pitch = gapless_fence.clone();
        let change_pitch = move |on| {
            fence_gapless(&gapless_before_change_pitch);
            let Some(ui) = weak.upgrade() else { return };
            player.borrow().set_preserve_pitch(on);
            ui.set_audio_preserve_pitch(on);
        };
        ui.on_audio_toggle_preserve_pitch(change_pitch.clone());
        ui.on_video_toggle_preserve_pitch(change_pitch);
    }
    equalizer::install(&ui, &profile, &player);

    // ---- Видео-режим: скорость, петля, шаг, геометрия, кроп, цвет ----
    {
        let trim = Rc::clone(&video_trim);
        let weak = ui.as_weak();
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let start = Rc::clone(&start_video_timer);
        ui.on_video_trim_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let target = {
                let mut selection = trim.borrow_mut();
                let was_looping = selection.loop_enabled();
                selection.toggle_grips();
                if !was_looping && selection.loop_enabled() {
                    selection.outside_loop_target(player.borrow().position_us().unwrap_or(0))
                } else {
                    None
                }
            };
            sync_video_trim(&ui, &trim.borrow());
            if let Some(target) = target {
                seek_video_trim(&ui, &trim, &renderer, &player, target);
                start();
            }
        });
    }
    {
        let trim = Rc::clone(&video_trim);
        let weak = ui.as_weak();
        ui.on_video_trim_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            trim.borrow_mut().reset();
            sync_video_trim(&ui, &trim.borrow());
        });
    }
    {
        let trim = Rc::clone(&video_trim);
        let weak = ui.as_weak();
        ui.on_video_trim_edge(move |is_start, ratio| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_has_video() {
                return;
            }
            trim.borrow_mut().set_edge_ratio(is_start, ratio);
            sync_video_trim(&ui, &trim.borrow());
        });
    }
    {
        let trim = Rc::clone(&video_trim);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_video_set_point_a(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !player.borrow().has_video() {
                return;
            }
            let Some(us) = player.borrow().position_us() else {
                return;
            };
            let mut trim = trim.borrow_mut();
            trim.reveal_grips();
            trim.set_start_us(us);
            sync_video_trim(&ui, &trim);
        });
    }
    {
        let trim = Rc::clone(&video_trim);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_video_set_point_b(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !player.borrow().has_video() {
                return;
            }
            let Some(us) = player.borrow().position_us() else {
                return;
            };
            let mut trim = trim.borrow_mut();
            trim.reveal_grips();
            trim.set_end_us(us);
            sync_video_trim(&ui, &trim);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_video_reset_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_video_trim_reset();
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let video_timer = Rc::clone(&video_timer);
        let audio_timer = Rc::clone(&audio_timer);
        let start_video_timer = Rc::clone(&start_video_timer);
        let weak = ui.as_weak();
        ui.on_video_step(move |dir| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_has_video() {
                return;
            }
            let Some(anchor) = renderer.borrow().video_pass().step_anchor() else {
                return;
            };
            // Шаг ставит видео на паузу (та же ветка, что у toggle-play).
            if ui.get_playing() {
                player.borrow_mut().pause();
                ui.set_playing(false);
                audio_timer.stop();
                renderer
                    .borrow_mut()
                    .video_pass_mut()
                    .on_pause_changed(true);
                video_timer.stop();
            }
            let forward = dir > 0;
            if !forward && anchor == 0 {
                return;
            }
            // Some containers index keyframes by DTS. Give B-frame reordering
            // and coarse time bases room before the previous-frame boundary.
            // Only decoded PTS determines which frame is chosen.
            let search = if forward {
                anchor
            } else {
                anchor.saturating_sub(500_000)
            };
            if let Err(err) = player.borrow_mut().seek(search) {
                ui.set_status_text(format!("Видео: {err}").into());
                return;
            }
            renderer
                .borrow_mut()
                .video_pass_mut()
                .begin_step(anchor, forward);
            // Тик держится, пока шаг добирает кадры (затем сам остановится).
            start_video_timer();
            ui.window().request_redraw();
        });
    }
    // Геометрия: поворот (четверти CW), отражения, аспект — без
    // пересоздания VideoSession (GPU-only, uniform/crop libplacebo).
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_set_rotation(move |q| {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.quarter_turns = (q.clamp(0, 3) as u8) % 4;
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_toggle_flip_h(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.flip_h = !cur.flip_h;
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_toggle_flip_v(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.flip_v = !cur.flip_v;
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_view(move |zoom, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_media_mode() != 3 || ui.get_video_crop_open() {
                return;
            }
            renderer
                .borrow_mut()
                .video_pass_mut()
                .adjust_viewport(zoom, x, y);
            sync_video_view(&ui, &renderer);
            ui.window().request_redraw();
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_view_set_percent(move |percent| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_media_mode() != 3 || ui.get_video_crop_open() {
                return;
            }
            renderer
                .borrow_mut()
                .video_pass_mut()
                .set_viewport_percent(percent);
            sync_video_view(&ui, &renderer);
            ui.window().request_redraw();
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_view_pan(move |x, y| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_media_mode() != 3 || ui.get_video_crop_open() || !ui.get_video_minimap_valid()
            {
                return;
            }
            renderer.borrow_mut().video_pass_mut().pan_viewport_to(x, y);
            sync_video_view(&ui, &renderer);
            ui.window().request_redraw();
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_set_aspect(move |a| {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.aspect = video_tools::AspectMode::from_index(a);
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_reset_geo(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.quarter_turns = 0;
            cur.flip_h = false;
            cur.flip_v = false;
            cur.aspect = video_tools::AspectMode::default();
            cur.view = Default::default();
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    // Undo/Redo/Сброс стека правок видео.
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_undo(move || {
            let Some(ui) = weak.upgrade() else { return };
            if history.borrow_mut().undo().is_some() {
                sync_video_edits(&ui, &renderer, &history);
            }
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_redo(move || {
            let Some(ui) = weak.upgrade() else { return };
            if history.borrow_mut().redo().is_some() {
                sync_video_edits(&ui, &renderer, &history);
            }
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_reset_edits(move || {
            let Some(ui) = weak.upgrade() else { return };
            history
                .borrow_mut()
                .push_state(video_tools::VideoEdits::default());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        // «До/После»: удержание клавиши \ или кнопки тулбара.
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_compare_hold(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            let active = on && !history.borrow().current().is_neutral();
            if ui.get_video_compare_active() != active {
                renderer.borrow_mut().video_pass_mut().set_compare(active);
                ui.set_video_compare_active(active);
                clear_video_minimap(&ui);
                sync_video_view(&ui, &renderer);
            }
            ui.window().request_redraw();
        });
    }
    // Кроп видео: режим редактирования, жесты рамки, пресеты, применение.
    {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let drag = Rc::clone(&video_crop_drag);
        let ratio = Rc::clone(&video_crop_ratio);
        let weak = ui.as_weak();
        ui.on_video_crop_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_video_crop_open() {
                ui.set_video_crop_open(false);
                *editing.borrow_mut() = None;
                *drag.borrow_mut() = None;
                sync_video_edits(&ui, &renderer, &history);
            } else {
                ui.set_video_speed_open(false);
                ui.set_video_geo_open(false);
                ui.set_video_color_open(false);
                ui.set_video_zoom_open(false);
                ui.set_video_crop_open(true);
                ui.set_video_crop_ratio_index(ratio.get());
                // Начальная рамка — текущий кроп (или весь кадр).
                let Some(angle) = player.borrow().video_session().map(|s| s.info.rotation_deg)
                else {
                    ui.set_video_crop_open(false);
                    return;
                };
                *editing.borrow_mut() = history.borrow().current().crop_draft(angle);
                *drag.borrow_mut() = None;
                // Рендер без кропа (без скачка размера при входе).
                sync_video_edits(&ui, &renderer, &history);
                sync_video_crop_ui(&ui, &player, &history, &editing);
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let weak = ui.as_weak();
        let renderer = Rc::clone(&renderer);
        ui.on_video_crop_hit(move |x, y| {
            let Some(ui) = weak.upgrade() else { return 0 };
            if !ui.get_video_crop_open() || renderer.borrow().video_pass().shown_pix_fmt().is_none()
            {
                return 0;
            }
            let Some(disp) = video_display_rect(&ui, &player, &history) else {
                return 0;
            };
            let draft = editing
                .borrow()
                .map_or(disp, |c| video_tools::crop_to_rect(c, disp));
            video_tools::crop_cursor_code(x, y, disp, draft)
        });
    }
    {
        let player = Rc::clone(&player);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let drag = Rc::clone(&video_crop_drag);
        let weak = ui.as_weak();
        let renderer = Rc::clone(&renderer);
        ui.on_video_crop_drag_start(move |x, y| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_video_crop_open() || renderer.borrow().video_pass().shown_pix_fmt().is_none()
            {
                return;
            }
            let Some(disp) = video_display_rect(&ui, &player, &history) else {
                return;
            };
            if !disp.contains(x, y) {
                return;
            }
            let cur_rect = editing
                .borrow()
                .map_or(disp, |c| video_tools::crop_to_rect(c, disp));
            // Хит-тест: углы -> стороны -> перенос; вне рамки — новое
            // выделение от точки (ручка BottomRight).
            let (handle, rect) = match video_tools::crop_hit_test(x, y, cur_rect) {
                Some(h) => (h, cur_rect),
                None => (
                    video_tools::CropHandle::BottomRight,
                    video_tools::Rect::new(
                        x,
                        y,
                        video_tools::CROP_MIN_PX,
                        video_tools::CROP_MIN_PX,
                    ),
                ),
            };
            *drag.borrow_mut() = Some(VideoCropDrag {
                handle,
                start: rect,
                start_x: x,
                start_y: y,
            });
        });
    }
    {
        let player = Rc::clone(&player);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let drag = Rc::clone(&video_crop_drag);
        let ratio = Rc::clone(&video_crop_ratio);
        let weak = ui.as_weak();
        ui.on_video_crop_drag_move(move |x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(disp) = video_display_rect(&ui, &player, &history) else {
                return;
            };
            let Some(d) = *drag.borrow() else { return };
            let rect = video_tools::crop_apply_drag(
                d.handle,
                d.start,
                x - d.start_x,
                y - d.start_y,
                disp,
                video_tools::CROP_MIN_PX,
                video_tools::crop_ratio_preset(ratio.get()),
            );
            *editing.borrow_mut() = Some(video_tools::rect_to_crop(rect, disp, disp.w, disp.h));
            sync_video_crop_ui(&ui, &player, &history, &editing);
        });
    }
    {
        let drag = Rc::clone(&video_crop_drag);
        ui.on_video_crop_drag_end(move || {
            // Dragging updates only the draft. Apply is one undo step.
            drag.borrow_mut().take();
        });
    }
    {
        let player = Rc::clone(&player);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let drag = Rc::clone(&video_crop_drag);
        let weak = ui.as_weak();
        ui.on_video_crop_resize(move || {
            let Some(ui) = weak.upgrade() else { return };
            drag.borrow_mut().take();
            sync_video_crop_ui(&ui, &player, &history, &editing);
        });
    }
    {
        let player = Rc::clone(&player);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let ratio = Rc::clone(&video_crop_ratio);
        let weak = ui.as_weak();
        ui.on_video_crop_preset(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            if i < 0 {
                *editing.borrow_mut() = None;
                ratio.set(0);
                ui.set_video_crop_ratio_index(0);
                sync_video_crop_ui(&ui, &player, &history, &editing);
                return;
            }
            ratio.set(i.clamp(0, 4));
            ui.set_video_crop_ratio_index(ratio.get());
            let Some(disp) = video_display_rect(&ui, &player, &history) else {
                return;
            };
            let cur_rect = editing
                .borrow()
                .map_or(disp, |c| video_tools::crop_to_rect(c, disp));
            let rect = video_tools::crop_preset_rect(
                cur_rect,
                video_tools::crop_ratio_preset(ratio.get()),
                disp,
            );
            *editing.borrow_mut() = Some(video_tools::rect_to_crop(rect, disp, disp.w, disp.h));
            sync_video_crop_ui(&ui, &player, &history, &editing);
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let drag = Rc::clone(&video_crop_drag);
        let weak = ui.as_weak();
        let player = Rc::clone(&player);
        ui.on_video_crop_apply(move || {
            let Some(ui) = weak.upgrade() else { return };
            let final_crop = *editing.borrow();
            let mut cur = history.borrow().current().clone();
            let Some(angle) = player.borrow().video_session().map(|s| s.info.rotation_deg) else {
                return;
            };
            cur.apply_crop(final_crop, angle);
            history.borrow_mut().push_state(cur);
            ui.set_video_crop_open(false);
            *editing.borrow_mut() = None;
            *drag.borrow_mut() = None;
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let history = Rc::clone(&video_history);
        let editing = Rc::clone(&video_crop_editing);
        let drag = Rc::clone(&video_crop_drag);
        let weak = ui.as_weak();
        ui.on_video_crop_cancel(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_video_crop_open(false);
            *editing.borrow_mut() = None;
            *drag.borrow_mut() = None;
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    // Keep the pre-drag entry intact, including a just-applied preset.
    // The first real change creates an undo step. Coalesce only later samples.
    {
        let dragging = Rc::new(Cell::new(false));
        let flag = dragging.clone();
        ui.on_video_color_drag_start(move |_| flag.set(false));
        let flag = dragging.clone();
        let edits = Rc::clone(&video_history);
        let target = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_color_drag_end(move |_| {
            flag.set(false);
            let Some(ui) = weak.upgrade() else { return };
            sync_video_edits(&ui, &target, &edits);
        });
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        let video_trim = Rc::clone(&video_trim);
        ui.on_video_color_changed(move |field, v| {
            let Some(ui) = weak.upgrade() else { return };
            let field = field.clamp(0, video_tools::COLOR_FIELDS as i32 - 1) as usize;
            let mut cur = history.borrow().current().clone();
            video_tools::set_color_field(&mut cur.color, field, v.clamp(0.0, 1.0));
            if history.borrow().current() == &cur {
                return;
            }
            if dragging.replace(true) {
                history.borrow_mut().update_current(cur.clone());
            } else {
                history.borrow_mut().push_state(cur.clone());
            }
            renderer
                .borrow_mut()
                .video_pass_mut()
                .set_edits(cur.clone());
            let (vals, texts) = video_color_models(&cur);
            ui.set_video_color_values(slint::ModelRc::new(slint::VecModel::from(vals)));
            ui.set_video_color_texts(slint::ModelRc::new(slint::VecModel::from(texts)));
            ui.set_video_edited(video_has_export_edits(&cur));
            ui.set_video_export_highlight(
                ui.get_has_video() && video_trim.borrow().export_highlight(&cur),
            );
            ui.window().request_redraw();
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_color_value_entered(move |field, text| {
            let Some(ui) = weak.upgrade() else { return };
            let field = field.clamp(0, video_tools::COLOR_FIELDS as i32 - 1) as usize;
            let mut cur = history.borrow().current().clone();
            if video_tools::set_color_value_text(&mut cur.color, field, &text) {
                history.borrow_mut().push_state(cur.clone());
                sync_video_edits(&ui, &renderer, &history);
            }
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_color_reset_param(move |field| {
            let Some(ui) = weak.upgrade() else { return };
            let field = field.clamp(0, video_tools::COLOR_FIELDS as i32 - 1) as usize;
            let mut cur = history.borrow().current().clone();
            video_tools::reset_color_field(&mut cur.color, field);
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        let history = Rc::clone(&video_history);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_video_color_reset_all(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.color = render::image_edit::ColorAdjustment::default();
            history.borrow_mut().push_state(cur.clone());
            sync_video_edits(&ui, &renderer, &history);
        });
    }
    {
        // Снимок кадра (F12 / кнопка / пункт меню): av_frame_ref в UI-потоке,
        // конверсия libswscale + PNG строго в рабочем потоке (инвариант №3),
        // сохранение рядом с видео (фолбэк — Изображения) + буфер обмена.
        let renderer = Rc::clone(&renderer);
        let current_media = Rc::clone(&current_media);
        let show_toast = Rc::clone(&show_toast);
        let weak = ui.as_weak();
        enum Shot {
            Raster(render::video_pass::SnapshotCapture),
            Display(crossbeam_channel::Receiver<render::video_pass::DisplayPixels>),
        }
        let snapshot = Rc::new(move |source_pixels: bool, display: bool| {
            let Some((path, router::MediaKind::Video)) = current_media.borrow().clone() else {
                return;
            };
            let Some(slot) = slots.iter().find(|timer| !timer.running()) else {
                show_toast("Дождитесь сохранения снимков");
                return;
            };
            let (shot, label, suffix) = if display {
                let Some(ui) = weak.upgrade() else { return };
                let Some(rx) = renderer
                    .borrow_mut()
                    .video_pass_mut()
                    .request_display(&path)
                else {
                    show_toast("Дождитесь отрисовки кадра");
                    return;
                };
                ui.window().request_redraw();
                (Shot::Display(rx), "Видео без интерфейса", "_display")
            } else {
                let Some(capture) = renderer
                    .borrow()
                    .video_pass()
                    .snapshot_capture(source_pixels)
                else {
                    show_toast("Нет кадра для снимка");
                    return;
                };
                if source_pixels {
                    (Shot::Raster(capture), "Исходный кадр", "_source")
                } else {
                    (Shot::Raster(capture), "Снимок кадра", "")
                }
            };
            let save = move || -> anyhow::Result<PathBuf> {
                let mut file_name = media::snapshot::snapshot_file_name(Some(&path));
                if !suffix.is_empty()
                    && let Some(base) = file_name.strip_suffix(".png")
                {
                    file_name = format!("{base}{suffix}.png");
                }
                let dirs = media::snapshot::snapshot_dirs(Some(&path));
                let png = match shot {
                    Shot::Raster(capture) => {
                        let job = media::snapshot::SnapshotJob {
                            frame: capture.frame,
                            crop: capture.crop,
                            quarters: capture.quarters,
                            flip_h: capture.flip_h,
                            flip_v: capture.flip_v,
                            color: capture.color,
                            file_name,
                        };
                        // SAFETY: job owns the captured reference through PNG conversion.
                        let png = unsafe { media::snapshot::render_snapshot_png(&job) }?;
                        file_name = job.file_name;
                        png
                    }
                    Shot::Display(rx) => media::snapshot::display_png(rx)?,
                };
                let saved = media::snapshot::write_png(&png, &file_name, &dirs)?;
                if std::env::var_os("KOMA_NO_CLIPBOARD").is_none() {
                    let _ = crate::clipboard::copy_image_png(&png);
                }
                Ok(saved)
            };
            let worker = std::thread::Builder::new()
                .name("video-png".into())
                .spawn(save);
            let mut worker = match worker {
                Ok(worker) => Some(worker),
                Err(err) => {
                    show_toast(&format!("{label}: {err}"));
                    return;
                }
            };
            let poll = Rc::downgrade(slot);
            let show_toast = Rc::clone(&show_toast);
            slot.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
                if worker.as_ref().is_some_and(|job| job.is_finished()) {
                    if let Some(timer) = poll.upgrade() {
                        timer.stop();
                    }
                    if let Some(job) = worker.take() {
                        match job.join() {
                            Ok(Ok(saved)) => show_toast(&format!("{label}: {}", saved.display())),
                            Ok(Err(err)) => {
                                tracing::error!(target: "video", error = %err, "снимок кадра не удался");
                                show_toast(&format!("{label}: {err}"));
                            }
                            Err(_) => show_toast("Сбой сохранения снимка"),
                        }
                    }
                }
            });
        });
        let raster = Rc::clone(&snapshot);
        ui.on_video_snapshot(move |original| raster(original, false));
        ui.on_video_display_shot(move || snapshot(false, true));
    }

    // ---- Спектроанализатор аудио ----
    {
        let player = Rc::clone(&player);
        let viz_timer = Rc::clone(&viz_timer);
        let viz_processor = Rc::clone(&viz_processor);
        let start_viz = Rc::clone(&start_viz_timer);
        let weak = ui.as_weak();
        ui.on_audio_toggle_viz(move || {
            let Some(ui) = weak.upgrade() else { return };
            let viz_open = !ui.get_audio_viz_open();
            ui.set_audio_viz_open(viz_open);
            player.borrow().set_visualizer_enabled(viz_open);
            if viz_open {
                start_viz();
            } else {
                viz_timer.stop();
                if let Some(proc) = viz_processor.borrow_mut().as_mut() {
                    proc.reset();
                }
                let zeroes = vec![0.0_f32; audio::visualizer::SPECTRUM_BANDS];
                ui.set_audio_viz_bands(slint::ModelRc::new(slint::VecModel::from(zeroes)));
            }
        });
    }

    // ---- Неразрушающий редактор аудио (Trim, Fade, Gain) ----
    {
        let player = Rc::clone(&player);
        let history = Rc::clone(&audio_edit_history);
        let weak = ui.as_weak();
        let gapless_before_audio_toggle_edit = gapless_fence.clone();
        ui.on_audio_toggle_edit(move || {
            fence_gapless(&gapless_before_audio_toggle_edit);
            let Some(ui) = weak.upgrade() else { return };
            let next_open = !ui.get_audio_edit_open();
            ui.set_audio_edit_open(next_open);
            if next_open {
                let dur = ui.get_duration_sec() as f64;
                if !dur.is_finite() || dur <= 0.0 {
                    ui.set_audio_edit_open(false);
                    ui.set_status_text("Для редактирования нужна длительность трека".into());
                    return;
                }
                if history.borrow().current().trim_end_sec == 0.0 {
                    *history.borrow_mut() =
                        audio::edit::AudioEditHistory::new(audio::edit::AudioEditState {
                            trim_end_sec: dur,
                            ..Default::default()
                        });
                }
                let initial = history.borrow().current().clone();
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                player.borrow().set_edit_preview(
                    true,
                    initial.trim_start_sec as f32,
                    initial.trim_end_sec as f32,
                    initial.fade_in_sec as f32,
                    initial.fade_out_sec as f32,
                    initial.gain_db as f32,
                );
            } else {
                ui.set_audio_edit_playing_selection(false);
                player
                    .borrow()
                    .set_edit_preview(false, 0.0, 0.0, 0.0, 0.0, 0.0);
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_closed(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_edit_playing_selection(false);
            }
            player
                .borrow()
                .set_edit_preview(false, 0.0, 0.0, 0.0, 0.0, 0.0);
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_undo(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            if history.borrow_mut().undo().is_some() {
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                let cur = history.borrow().current().clone();
                player.borrow().set_edit_preview(
                    true,
                    cur.trim_start_sec as f32,
                    cur.trim_end_sec as f32,
                    cur.fade_in_sec as f32,
                    cur.fade_out_sec as f32,
                    cur.gain_db as f32,
                );
            }
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_redo(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            if history.borrow_mut().redo().is_some() {
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                let cur = history.borrow().current().clone();
                player.borrow().set_edit_preview(
                    true,
                    cur.trim_start_sec as f32,
                    cur.trim_end_sec as f32,
                    cur.fade_in_sec as f32,
                    cur.fade_out_sec as f32,
                    cur.gain_db as f32,
                );
            }
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_trim_changed(move |s_ratio, e_ratio| {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let s_sec = (s_ratio as f64 * dur).clamp(0.0, dur);
            let e_sec = (e_ratio as f64 * dur).clamp(0.0, dur);
            let mut cur = history.borrow().current().clone();
            cur.trim_start_sec = s_sec.min(e_sec);
            cur.trim_end_sec = s_sec.max(e_sec);
            if cur.trim_end_sec <= cur.trim_start_sec {
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                return;
            }
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_seek(move |pos_ratio| {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let seek_sec = (pos_ratio as f64 * dur).clamp(0.0, dur);
            let seek_us = (seek_sec * 1.0e6) as u64;
            let _ = player.borrow_mut().seek(seek_us);
            ui.set_position_sec(seek_sec as f32);
            ui.set_position_text(fmt_time(seek_us).into());
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_start_edited(move |text| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(sec) = parse_time_ms(&text) {
                let dur = ui.get_duration_sec() as f64;
                let mut cur = history.borrow().current().clone();
                cur.trim_start_sec = sec.clamp(0.0, cur.trim_end_sec);
                if cur.trim_end_sec <= cur.trim_start_sec {
                    sync_audio_edit_ui(&ui, &history.borrow(), dur);
                    return;
                }
                history.borrow_mut().push_state(cur.clone());
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                player.borrow().set_edit_preview(
                    true,
                    cur.trim_start_sec as f32,
                    cur.trim_end_sec as f32,
                    cur.fade_in_sec as f32,
                    cur.fade_out_sec as f32,
                    cur.gain_db as f32,
                );
            }
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_end_edited(move |text| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(sec) = parse_time_ms(&text) {
                let dur = ui.get_duration_sec() as f64;
                let mut cur = history.borrow().current().clone();
                cur.trim_end_sec = sec.clamp(cur.trim_start_sec, dur.max(cur.trim_start_sec));
                if cur.trim_end_sec <= cur.trim_start_sec {
                    sync_audio_edit_ui(&ui, &history.borrow(), dur);
                    return;
                }
                history.borrow_mut().push_state(cur.clone());
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                player.borrow().set_edit_preview(
                    true,
                    cur.trim_start_sec as f32,
                    cur.trim_end_sec as f32,
                    cur.fade_in_sec as f32,
                    cur.fade_out_sec as f32,
                    cur.gain_db as f32,
                );
            }
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_set_start_current(move || {
            let Some(ui) = weak.upgrade() else { return };
            let cur_sec = player
                .borrow()
                .position_us()
                .map_or(0.0, |us| us as f64 / 1.0e6);
            let dur = ui.get_duration_sec() as f64;
            let mut cur = history.borrow().current().clone();
            cur.trim_start_sec = cur_sec.clamp(0.0, cur.trim_end_sec);
            if cur.trim_end_sec <= cur.trim_start_sec {
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                return;
            }
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_set_end_current(move || {
            let Some(ui) = weak.upgrade() else { return };
            let cur_sec = player
                .borrow()
                .position_us()
                .map_or(0.0, |us| us as f64 / 1.0e6);
            let dur = ui.get_duration_sec() as f64;
            let mut cur = history.borrow().current().clone();
            cur.trim_end_sec = cur_sec.clamp(cur.trim_start_sec, dur.max(cur.trim_start_sec));
            if cur.trim_end_sec <= cur.trim_start_sec {
                sync_audio_edit_ui(&ui, &history.borrow(), dur);
                return;
            }
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let start_audio_poll = Rc::clone(&start_audio_poll);
        let weak = ui.as_weak();
        ui.on_audio_edit_toggle_play_selection(move || {
            let Some(ui) = weak.upgrade() else { return };
            let cur_sel = !player.borrow().dsp_params().selection_only();
            ui.set_audio_edit_playing_selection(cur_sel);
            ui.invoke_audio_reset_loop();
            player.borrow().preview_selection(cur_sel);
            if cur_sel {
                let cur = history.borrow().current().clone();
                let start_us = (cur.trim_start_sec * 1.0e6) as u64;
                let _ = player.borrow_mut().seek(start_us);
                ui.set_position_sec(cur.trim_start_sec as f32);
                ui.set_position_text(fmt_time(start_us).into());
                if !ui.get_playing() {
                    player.borrow_mut().resume();
                    ui.set_playing(true);
                    start_audio_poll();
                }
            }
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_fade_in_changed(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let fade_sec = (v.clamp(0.0, 1.0) * 10.0) as f64;
            let mut cur = history.borrow().current().clone();
            cur.fade_in_sec = fade_sec;
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_fade_in_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let mut cur = history.borrow().current().clone();
            cur.fade_in_sec = 0.0;
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_fade_out_changed(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let fade_sec = (v.clamp(0.0, 1.0) * 10.0) as f64;
            let mut cur = history.borrow().current().clone();
            cur.fade_out_sec = fade_sec;
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_fade_out_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let mut cur = history.borrow().current().clone();
            cur.fade_out_sec = 0.0;
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_gain_changed(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let db = (-24.0 + v.clamp(0.0, 1.0) * 48.0) as f64;
            let mut cur = history.borrow().current().clone();
            cur.gain_db = db;
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_audio_edit_gain_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dur = ui.get_duration_sec() as f64;
            let mut cur = history.borrow().current().clone();
            cur.gain_db = 0.0;
            history.borrow_mut().push_state(cur.clone());
            sync_audio_edit_ui(&ui, &history.borrow(), dur);
            player.borrow().set_edit_preview(
                true,
                cur.trim_start_sec as f32,
                cur.trim_end_sec as f32,
                cur.fade_in_sec as f32,
                cur.fade_out_sec as f32,
                cur.gain_db as f32,
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let show_toast = Rc::clone(&show_toast);
        let weak = ui.as_weak();
        let media = Rc::clone(&current_media);
        let timer = Rc::new(slint::Timer::default());
        let generation = Rc::clone(&playlist_generation);
        ui.on_audio_edit_normalize(move || {
            if timer.running() {
                return;
            }
            let Some((path, router::MediaKind::Audio)) = media.borrow().clone() else {
                return;
            };
            let state = history.borrow().current().clone();
            let id = generation.get();
            let generation = generation.clone();
            let (tx, rx) = crossbeam_channel::bounded(1);
            let stop = Arc::new(AtomicBool::new(false));
            let cancel = stop.clone();
            let selection = state.clone();
            let Some(version) = player.borrow().music_version else {
                show_toast("Не удалось проверить источник");
                return;
            };
            if let Err(error) =
                std::thread::Builder::new()
                    .name("audio-peak".into())
                    .spawn(move || {
                        let result = (|| -> anyhow::Result<f32> {
                            version.verify(&path)?;
                            let gain = audio::export::selection_gain(&path, selection, &cancel)?;
                            version.verify(&path)?;
                            Ok(gain)
                        })();
                        let _ = tx.send(result);
                    })
            {
                show_toast(&error.to_string());
                return;
            }
            show_toast("Анализ пиков…");
            let (history, player, weak, toast) = (
                history.clone(),
                player.clone(),
                weak.clone(),
                show_toast.clone(),
            );
            let tick = Rc::downgrade(&timer);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(80),
                move || {
                    let Some(timer) = tick.upgrade() else { return };
                    let Some(ui) = weak.upgrade() else {
                        timer.stop();
                        return;
                    };
                    if generation.get() != id
                        || !ui.get_audio_edit_open()
                        || history.borrow().current() != &state
                        || ui.get_audio_export_open()
                    {
                        stop.store(true, Ordering::Relaxed);
                    }
                    let result = match rx.try_recv() {
                        Err(crossbeam_channel::TryRecvError::Empty) => return,
                        Err(_) => Err(anyhow::anyhow!("Ошибка анализа")),
                        Ok(result) => result,
                    };
                    timer.stop();
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let gain = match result {
                        Ok(value) => value,
                        Err(error) => {
                            toast(&error.to_string());
                            return;
                        }
                    };
                    let mut next = state.clone();
                    next.gain_db = gain as f64;
                    history.borrow_mut().push_state(next);
                    sync_audio_edit_ui(&ui, &history.borrow(), ui.get_duration_sec() as f64);
                    player.borrow().set_edit_preview(
                        true,
                        state.trim_start_sec as f32,
                        state.trim_end_sec as f32,
                        state.fade_in_sec as f32,
                        state.fade_out_sec as f32,
                        gain,
                    );
                    toast(&format!("Нормализация: {gain:+.1} dB"));
                },
            );
        });
    }
    {
        let history = Rc::clone(&audio_edit_history);
        let weak = ui.as_weak();
        ui.on_audio_edit_toggle_include_eq(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            let mut cur = history.borrow().current().clone();
            cur.include_eq_and_speed = on;
            history.borrow_mut().push_state(cur);
            sync_audio_edit_ui(&ui, &history.borrow(), ui.get_duration_sec() as f64);
        });
    }

    // ---- Экспорт аудио («Сохранить как…») ----
    {
        let export_formats = Rc::clone(&export_formats);
        let current_media = Rc::clone(&current_media);
        let weak = ui.as_weak();
        let scan = Rc::new(slint::Timer::default());
        let generation = Rc::clone(&playlist_generation);
        let gapless_before_audio_edit_open_export = gapless_fence.clone();
        ui.on_audio_edit_open_export(move || {
            fence_gapless(&gapless_before_audio_edit_open_export);
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_audio_export_exporting() {
                ui.set_audio_export_open(true);
                return;
            }
            if scan.running() {
                return;
            }
            let (tx, rx) = crossbeam_channel::bounded(1);
            let task = std::thread::Builder::new()
                .name("audio-encoders".into())
                .spawn(move || {
                    let _ = tx.send(audio::export::get_available_export_formats());
                });
            if let Err(e) = task {
                ui.set_status_text(e.to_string().into());
                return;
            }
            let id = generation.get();
            let generation = generation.clone();
            let weak = ui.as_weak();
            let current_media = current_media.clone();
            let export_formats = export_formats.clone();
            let timer = Rc::downgrade(&scan);
            scan.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(50),
                move || {
                    let formats = match rx.try_recv() {
                        Ok(list) => list,
                        Err(crossbeam_channel::TryRecvError::Empty) => return,
                        Err(_) => Vec::new(),
                    };
                    if let Some(scan) = timer.upgrade() {
                        scan.stop();
                    }
                    let Some(ui) = weak.upgrade() else { return };
                    if generation.get() != id || ui.get_media_mode() != 2 {
                        return;
                    }
                    let labels: Vec<SharedString> =
                        formats.iter().map(|f| f.label().into()).collect();
                    *export_formats.borrow_mut() = formats;
                    ui.set_audio_export_formats(slint::ModelRc::new(slint::VecModel::from(labels)));
                    ui.set_audio_export_selected_format(0);
                    ui.set_audio_export_lossy(false);
                    ui.set_audio_export_selected_bitrate(3); // 256 kbps
                    ui.set_audio_export_exporting(false);
                    ui.set_audio_export_progress(0.0);
                    ui.set_audio_export_status(String::new().into());

                    if let Some((path, _)) = current_media.borrow().as_ref() {
                        let parent = path.parent().unwrap_or(Path::new(""));
                        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("track");
                        let ext = export_formats
                            .borrow()
                            .first()
                            .map_or("wav", |f| f.extension());
                        let default_output = parent.join(format!("{stem}_edited.{ext}"));
                        ui.set_audio_export_path(
                            default_output.to_string_lossy().to_string().into(),
                        );
                    }
                    ui.set_audio_export_open(true);
                },
            );
        });
    }
    {
        let export_formats = Rc::clone(&export_formats);
        let weak = ui.as_weak();
        ui.on_audio_export_select_format(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let idx = idx as usize;
            let formats = export_formats.borrow();
            if let Some(fmt) = formats.get(idx) {
                ui.set_audio_export_selected_format(idx as i32);
                use audio::export::AudioExportFormat::{Aac, Mp3, Ogg};
                ui.set_audio_export_lossy(matches!(fmt, Mp3 | Aac | Ogg));
                if audio::export::SYSTEM_AAC
                    && matches!(fmt, Aac)
                    && ui.get_audio_export_selected_bitrate() > 2
                {
                    ui.set_audio_export_selected_bitrate(2); // 192 kbps works for both mono and stereo.
                }
                let cur_path = PathBuf::from(ui.get_audio_export_path().as_str());
                let new_path = cur_path.with_extension(fmt.extension());
                ui.set_audio_export_path(new_path.to_string_lossy().to_string().into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_export_select_bitrate(move |idx| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_export_selected_bitrate(idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_export_browse(move || {
            let Some(ui) = weak.upgrade() else { return };
            let cur_path = PathBuf::from(ui.get_audio_export_path().as_str());
            let initial_name = cur_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("output.wav");
            let filters = &[("Аудио", &["wav", "flac", "mp3", "m4a", "ogg"][..])];
            if let Some(chosen) = dialog::save_file("Экспорт аудио", filters, initial_name)
            {
                ui.set_audio_export_path(chosen.to_string_lossy().to_string().into());
            }
        });
    }
    {
        let export_formats = Rc::clone(&export_formats);
        let export_cancel = Rc::clone(&export_cancel_flag);
        let current_media = Rc::clone(&current_media);
        let history = Rc::clone(&audio_edit_history);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let submitted = Rc::new(RefCell::new(None));
        let snapshot = Rc::clone(&submitted);
        let saved = Rc::clone(&history);
        ui.on_audio_export_completed(move || {
            if let Some(state) = snapshot.borrow_mut().take() {
                saved.borrow_mut().mark_exported(state);
            }
        });
        ui.on_audio_export_start(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_audio_export_exporting() {
                return;
            }
            if ui.global::<ExportPanel>().get_busy() {
                ui.set_audio_export_status("Дождитесь завершения экспорта видео".into());
                return;
            }
            let out_path = PathBuf::from(ui.get_audio_export_path().as_str());
            let formats = export_formats.borrow();
            let fmt_idx = ui.get_audio_export_selected_format() as usize;
            let Some(&format) = formats.get(fmt_idx) else {
                return;
            };
            let bitrate_idx = ui.get_audio_export_selected_bitrate();
            let bitrate_kbps = match bitrate_idx {
                0 => 96,
                1 => 128,
                2 => 192,
                3 => 256,
                4 => 320,
                _ => 256,
            };
            let Some((src_path, _)) = current_media.borrow().clone() else {
                return;
            };
            let Some(version) = player.borrow().music_version else {
                ui.set_audio_export_status("Не удалось подтвердить исходный файл".into());
                return;
            };
            let edit_state = history.borrow().current().clone();
            *submitted.borrow_mut() = Some(edit_state.clone());
            let dsp_params = player.borrow().dsp_params().export_snapshot();

            let options = audio::export::AudioExportOptions {
                format,
                bitrate_kbps,
                edit: edit_state,
                source_version: Some(version),
            };

            let cancel = Arc::new(AtomicBool::new(false));
            *export_cancel.borrow_mut() = Some(Arc::clone(&cancel));

            ui.set_audio_export_exporting(true);
            ui.set_audio_export_progress(0.0);
            ui.set_audio_export_status("Экспорт...".into());

            let ui_weak_progress = ui.as_weak();
            let ui_weak_complete = ui.as_weak();
            if let Err(err) = audio::export::export_audio_async(
                src_path,
                out_path,
                options,
                dsp_params,
                cancel,
                move |progress| {
                    let ui_weak = ui_weak_progress.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_audio_export_progress(progress);
                        }
                    });
                },
                move |res| {
                    let ui_weak = ui_weak_complete.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_audio_export_exporting(false);
                            match res {
                                Ok(()) => {
                                    ui.invoke_audio_export_completed();
                                    ui.set_audio_export_status("Готово!".into());
                                    ui.set_audio_export_open(false);
                                    ui.set_toast("Экспорт аудио завершён успешно".into());
                                }
                                Err(err) => {
                                    ui.set_audio_export_status(format!("Ошибка: {err}").into());
                                    ui.set_toast(format!("Ошибка экспорта: {err}").into());
                                }
                            }
                        }
                    });
                },
            ) {
                ui.set_audio_export_exporting(false);
                ui.set_audio_export_status(err.to_string().into());
            }
        });
    }
    {
        let export_cancel = Rc::clone(&export_cancel_flag);
        let weak = ui.as_weak();
        ui.on_audio_export_cancel(move || {
            if let Some(cancel) = export_cancel.borrow().as_ref() {
                cancel.store(true, Ordering::Relaxed);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_export_status("Отмена…".into());
            }
        });
    }

    // ---- Редактор тегов аудио ----
    {
        let current_media = Rc::clone(&current_media);
        let tx = fs_tx.clone();
        let start = Rc::clone(&start_aux);
        let busy = Rc::clone(&fs_busy);
        let weak = ui.as_weak();
        let gapless_before_audio_toggle_tags = gapless_fence.clone();
        ui.on_audio_toggle_tags(move || {
            fence_gapless(&gapless_before_audio_toggle_tags);
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_audio_tags_open() {
                ui.set_audio_tags_open(false);
                return;
            }
            let Some((path, _)) = current_media.borrow().clone() else {
                return;
            };
            if busy.replace(true) {
                return;
            }
            let tx = tx.clone();
            start();
            std::thread::spawn(move || {
                let result = audio::tags::AudioMetadataTags::read_from_file(&path);
                let _ = tx.send(FsEvent::Tags {
                    path,
                    result: result.map(Box::new),
                    saved: false,
                });
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_title_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_title(s);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_artist_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_artist(s);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_album_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_album(s);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_album_artist_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_album_artist(s);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_year_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_year(s);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_track_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_track(s);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_audio_tags_disc_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_disc(s);
            }
        });
        let weak = ui.as_weak();
        ui.on_audio_tags_comment_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_comment(s);
            }
        });
        let weak = ui.as_weak();
        ui.on_audio_tags_genre_edited(move |s| {
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_tags_genre(s);
            }
        });
    }
    {
        let current_media = Rc::clone(&current_media);
        let tx = fs_tx.clone();
        let start = Rc::clone(&start_aux);
        let busy = Rc::clone(&fs_busy);
        let weak = ui.as_weak();
        ui.on_audio_tags_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some((path, _)) = current_media.borrow().clone() else {
                return;
            };
            let Some((source, version)) = tag_source.borrow().clone() else {
                return;
            };
            if source != path {
                return;
            }
            let tags = audio::tags::AudioMetadataTags {
                version,
                title: ui.get_audio_tags_title().trim().to_string(),
                artist: ui.get_audio_tags_artist().trim().to_string(),
                album: ui.get_audio_tags_album().trim().to_string(),
                album_artist: ui.get_audio_tags_album_artist().trim().to_string(),
                year: ui.get_audio_tags_year().trim().to_string(),
                track_number: ui.get_audio_tags_track().trim().to_string(),
                genre: ui.get_audio_tags_genre().trim().to_string(),
                disc_number: ui.get_audio_tags_disc().trim().to_string(),
                comment: ui.get_audio_tags_comment().to_string(),
            };
            if busy.replace(true) {
                return;
            }
            let tx = tx.clone();
            start();
            std::thread::spawn(move || {
                let result = tags.save_to_file(&path).map(|version| {
                    let mut tags = tags;
                    tags.version = Some(version);
                    tags
                });
                let _ = tx.send(FsEvent::Tags {
                    path,
                    result: result.map(Box::new),
                    saved: true,
                });
            });
        });
    }

    // ---- Настройки (панель + горячие клавиши) ----
    {
        let video_prefs = Rc::clone(&video_prefs);
        let weak = ui.as_weak();
        let player = Rc::clone(&player);
        let poll = Rc::clone(&start_audio_poll);
        let profile = profile.clone();
        let renderer = renderer.clone();
        let gapless_before_settings_toggle = gapless_fence.clone();
        ui.on_settings_toggle(move || {
            fence_gapless(&gapless_before_settings_toggle);
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_settings_open() {
                profile.project(&ui);
                refresh_settings_panel(&ui, &video_prefs.borrow());
                let decoder = player.borrow().video_session().map(|session| {
                    inspector::decoder_status(
                        &session.info,
                        session.hw_flag.load(std::sync::atomic::Ordering::Relaxed),
                        renderer.borrow().video_pass().shown_pix_fmt().is_some(),
                    )
                });
                ui.set_decoder_summary(decoder.unwrap_or_default().into());
                if !ui.get_has_video() {
                    let p = profile.read();
                    ui.set_shader_count(p.shaders.len() as i32);
                    ui.set_icc_path(
                        p.icc
                            .as_deref()
                            .map(|path| path.to_string_lossy().into_owned())
                            .unwrap_or_default()
                            .into(),
                    );
                }
                audio_summary(&ui, &player.borrow());
                if ui.get_media_mode() == 2 {
                    ui.set_output_name(player.borrow().output_name().unwrap_or("—").into());
                    match player.borrow_mut().refresh_outputs() {
                        Ok(()) => poll(),
                        Err(e) => ui.set_status_text(e.to_string().into()),
                    }
                }
            }
            ui.set_settings_open(!ui.get_settings_open());
            ui.window().request_redraw();
        });
    }
    {
        let weak = ui.as_weak();
        let player = Rc::clone(&player);
        let poll = Rc::clone(&start_audio_poll);
        let profile = profile.clone();
        let gapless_before_output_selected = gapless_fence.clone();
        ui.on_output_selected(move |index| {
            fence_gapless(&gapless_before_output_selected);
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_media_mode() != 2 {
                return;
            }
            let id = if index == 0 {
                None
            } else {
                let Some(device) = outputs
                    .borrow()
                    .get((index - 1) as usize)
                    .map(|d| d.id.clone())
                else {
                    return;
                };
                Some(device)
            };
            match player.borrow_mut().select_output(id.clone()) {
                Ok(()) => {
                    profile.change(|p| p.output = id);
                    poll();
                }
                Err(e) => ui.set_status_text(e.to_string().into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let profile = profile.clone();
        ui.on_settings_quality_changed(move |i| {
            profile.change(|p| p.quality = i.clamp(0, 2) as u8);
            let Some(ui) = weak.upgrade() else { return };
            ui.set_quality_index(i.clamp(0, 2));
            settings::global().set_quality(settings::Quality::from_u8(i.clamp(0, 2) as u8));
            ui.window().request_redraw();
        });
    }
    {
        let weak = ui.as_weak();
        let profile = profile.clone();
        ui.on_settings_deband_changed(move |v| {
            profile.change(|p| p.deband = v);
            settings::global().set_deband(v);
            if let Some(ui) = weak.upgrade() {
                ui.window().request_redraw();
            }
        });
    }
    {
        let weak = ui.as_weak();
        let profile = profile.clone();
        ui.on_settings_dither_changed(move |v| {
            profile.change(|p| p.dither = v);
            settings::global().set_dither(v);
            if let Some(ui) = weak.upgrade() {
                ui.window().request_redraw();
            }
        });
    }
    {
        let profile = profile.clone();
        ui.on_settings_hwaccel_changed(move |v| {
            profile.change(|p| p.hwaccel = v);
            // Применяется при следующем открытии/переоткрытии видео.
            settings::global().set_hwaccel(v && std::env::var_os("KOMA_DECODER_SW").is_none());
        });
    }
    {
        let weak = ui.as_weak();
        let renderer = renderer.clone();
        let player = player.clone();
        let profile = profile.clone();
        let project_mode = move |mode: settings::SubMode| {
            profile.change(|p| p.sub_mode = mode as u8);
            let Some(ui) = weak.upgrade() else { return };
            ui.set_sub_mode_index(mode as u8 as i32);
            let pos = player.borrow().position_us().unwrap_or_default();
            let text = renderer
                .borrow_mut()
                .video_pass_mut()
                .paused_subtitle(pos, ui.get_subtitle_delay_ms());
            ui.set_subtitle_text(text.unwrap_or_default().into());
            ui.window().request_redraw();
        };
        let apply = project_mode.clone();
        ui.on_settings_sub_mode_changed(move |i| {
            let mode = settings::SubMode::from_u8(i.clamp(0, 3) as u8);
            settings::global().set_sub_mode(mode);
            apply(mode);
        });
        ui.on_cycle_sub_mode(move || project_mode(settings::global().cycle_sub_mode()));
    }
    {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let start = Rc::clone(&start_video_timer);
        let weak = ui.as_weak();
        ui.on_settings_delay_changed(move |audio, value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut player = player.borrow_mut();
            let Some(session) = player.video_session() else { return };
            let Ok(value) = value.trim().parse::<i32>() else { return };
            let old = session.delays_ms();
            session.set_delays_ms(if audio { (value, old.1) } else { (old.0, value) });
            let new = session.delays_ms();
            if new == old {
                return;
            }
            ui.set_audio_delay_ms(new.0);
            ui.set_subtitle_delay_ms(new.1);
            let pos = player.position_us().unwrap_or(0);
            tracing::info!(target:"video", audio_ms=new.0, subtitles_ms=new.1, pos_us=pos, "media delays");
            if audio && player.video_has_audio() {
                if let Err(err) = player.seek(pos) {
                    ui.set_status_text(format!("Ошибка синхронизации: {err}").into());
                    return;
                }
                let mut renderer = renderer.borrow_mut();
                let pass = renderer.video_pass_mut();
                pass.on_seek();
                pass.on_sub_seek();
                clear_video_minimap(&ui);
                ui.set_subtitle_text(Default::default());
                start();
            } else if !audio && !ui.get_playing() {
                let text = renderer.borrow_mut().video_pass_mut().paused_subtitle(pos, new.1);
                ui.set_subtitle_text(text.unwrap_or_default().into());
            }
            ui.window().request_redraw();
        });
    }
    {
        let video_prefs = Rc::clone(&video_prefs);
        let reopen = Rc::clone(&reopen_video);
        let weak = ui.as_weak();
        ui.on_settings_audio_track_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_has_video() || !video_prefs.borrow_mut().select_audio(i) {
                return;
            }
            ui.set_audio_track_index(i);
            reopen();
        });
    }
    {
        let video_prefs = Rc::clone(&video_prefs);
        let reopen = Rc::clone(&reopen_video);
        let weak = ui.as_weak();
        ui.on_settings_sub_track_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_has_video() {
                return;
            }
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
                    } else if let Some(name) = prefs.external_names.get((i - 2 - n) as usize) {
                        SubSelection::External(name.clone())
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
                refresh_info_panel(
                    &ui,
                    &renderer,
                    &player,
                    &current_media,
                    &audio_info,
                    &gps_slot,
                );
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
            refresh_info_panel(
                &ui,
                &renderer,
                &player,
                &current_media,
                &audio_info,
                &gps_slot,
            );
            let model = ui.get_info_rows();
            let rows: Vec<InfoRow> = slint::Model::iter(&model).collect();
            let text = info_rows_to_text(&rows);
            if !clipboard::copy_text(&text) {
                tracing::warn!(target: "app", "копирование в буфер обмена не удалось");
                ui.set_status_text("Не удалось скопировать в буфер обмена".into());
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
        let profile = profile.clone();
        ui.on_slideshow_interval_changed(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_slideshow_interval(index.clamp(0, 3));
            profile.change(|p| p.slideshow = index.clamp(0, 3) as u8);
            image_preferences::project(&ui, &profile);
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
        let profile = profile.clone();
        ui.on_filmstrip_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let open = !ui.get_filmstrip_open();
            ui.set_filmstrip_open(open);
            profile.change(|p| p.filmstrip = open);
            image_preferences::project(&ui, &profile);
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
        let can_leave = Rc::clone(&can_leave);
        let open = open_resolved.clone();
        let pending = playlist_pending.clone();
        let queue_rollback = image_queue_rollback.clone();
        ui.global::<Collection>().on_activate(move |index, path| {
            let Some(ui) = weak.upgrade() else { return };
            let index = index as usize;
            let Some(item) = playlist.borrow().items().get(index).cloned() else {
                return;
            };
            if pending.get() || item.path != Path::new(path.as_str()) {
                return;
            }
            if ui.global::<Collection>().get_opened() {
                ui.global::<Collection>().invoke_dismiss();
            }
            if !can_leave(LeaveImage::Pick(index, item.path.clone())) {
                return;
            }
            if ui.get_media_mode() != 0
                && playlist.borrow().curated()
                && queue_rollback.borrow().is_none()
            {
                queue_rollback.replace(Some((playlist.borrow().clone(), None)));
            }
            if !playlist.borrow_mut().jump_index(index) {
                return;
            }
            if item.kind == router::MediaKind::Image && ui.get_media_mode() == 1 {
                sync_filmstrip(&ui, &playlist, &thumbs);
                switch_image(item.path, false);
            } else {
                open(item.path, Some(item.kind));
            }
        });
    }
    {
        // Панель «Треки»: тумблер (кнопка тулбара / клавиша T / пункт меню
        // ПКМ). Список заполняется мгновенно из плейлиста; теги/обложки
        // читает фоновый воркер (окно вокруг текущего индекса, лениво).
        let playlist = Rc::clone(&playlist);
        let track_metas = Rc::clone(&track_metas);
        let track_meta_in_flight = Rc::clone(&track_meta_in_flight);
        let track_meta_pending = Rc::clone(&track_meta_pending);
        let track_jobs = track_jobs_tx.clone();
        let start_aux = Rc::clone(&start_aux);
        let weak = ui.as_weak();
        let gapless_before_audio_list_toggle = gapless_fence.clone();
        ui.on_audio_list_toggle(move || {
            fence_gapless(&gapless_before_audio_list_toggle);
            let Some(ui) = weak.upgrade() else { return };
            let open = !ui.get_audio_list_open();
            ui.set_audio_list_open(open);
            if open {
                sync_audio_list(&ui, &playlist, &track_metas);
                if request_track_meta(
                    &playlist,
                    &track_metas,
                    &track_meta_in_flight,
                    &track_meta_pending,
                    &track_jobs,
                ) > 0
                {
                    start_aux();
                }
            }
            ui.window().request_redraw();
        });
    }
    {
        let queue = playlist.clone();
        let metas = track_metas.clone();
        let weak = ui.as_weak();
        let gapless_before_audio_list_remove = gapless_fence.clone();
        ui.on_audio_list_remove(move |index, value| {
            fence_gapless(&gapless_before_audio_list_remove);
            let index = index as usize;
            let Some(ui) = weak.upgrade() else { return };
            let path = PathBuf::from(value.as_str());
            let mut list = queue.borrow_mut();
            if ui.get_media_mode() != 2
                || list.position() == index
                || !list
                    .items()
                    .get(index)
                    .is_some_and(|m| m.path == path && m.kind == router::MediaKind::Audio)
            {
                return;
            }
            if !list.curated() {
                removed_tracks.borrow_mut().insert(path);
            }
            list.remove_at(index);
            drop(list);
            sync_audio_list(&ui, &queue, &metas);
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
        let can_leave = Rc::clone(&can_leave);
        let editor = Rc::clone(&editor);
        let current_media = Rc::clone(&current_media);
        let fs_tx = fs_tx.clone();
        let fs_busy = Rc::clone(&fs_busy);
        let start_aux = Rc::clone(&start_aux);
        let pause = Rc::clone(&pause_slideshow);
        Rc::new(move || {
            let Some((path, kind)) = current_media.borrow().clone() else {
                return;
            };
            if kind != router::MediaKind::Image || archive::is_archive_path(&path) || fs_busy.get()
            {
                return;
            }
            if editor.borrow().is_readonly_document() {
                return;
            }
            let Some(version) = editor.borrow().file_version() else {
                return;
            };
            if !can_leave(LeaveImage::Delete) {
                return;
            }
            fs_busy.set(true);
            pause();
            let tx = fs_tx.clone();
            start_aux();
            std::thread::spawn(move || {
                let result = files::trash_file(&path, version);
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
            let Some((path, kind)) = current_media.borrow().clone() else {
                return;
            };
            if kind != router::MediaKind::Image
                || archive::is_archive_path(&path)
                || ui.get_tiff_page_count() > 1
            {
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
        let editor = Rc::clone(&editor);
        let current_media = Rc::clone(&current_media);
        let fs_tx = fs_tx.clone();
        let fs_busy = Rc::clone(&fs_busy);
        let start_aux = Rc::clone(&start_aux);
        let weak = ui.as_weak();
        Rc::new(move |name, new_ext| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_rename_open(false);
            let Some((path, kind)) = current_media.borrow().clone() else {
                return;
            };
            if kind != router::MediaKind::Image || archive::is_archive_path(&path) || fs_busy.get()
            {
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
            let filename = format!("{name}.{target_ext}");
            if !files::valid_file_name(&filename) {
                ui.set_status_text("Недопустимое имя файла".into());
                return;
            }
            if editor.borrow().is_busy() {
                return;
            }
            if editor.borrow().is_readonly_document() {
                return;
            }
            let Some(version) = editor.borrow().file_version() else {
                return;
            };
            // A new suffix is an explicit conversion to a new file.
            // Retain the source and require the Save As dialog to confirm the copy.
            if target_ext != old_ext {
                let index = match target_ext.as_str() {
                    "png" => 0,
                    "jpg" | "jpeg" => 1,
                    "webp" => 2,
                    "bmp" => 3,
                    _ => {
                        ui.set_status_text("Формат сохранения не поддерживается".into());
                        return;
                    }
                };
                editor.borrow_mut().save_begin();
                editor.borrow_mut().save_format_changed(index);
                ui.set_save_format_index(index);
                ui.set_save_file_name(filename.into());
                return;
            }
            let new_path = path.with_file_name(filename);
            fs_busy.set(true);
            let tx = fs_tx.clone();
            start_aux();
            std::thread::spawn(move || {
                let result = files::rename_image(&path, &new_path, version);
                let _ = tx.send(FsEvent::Renamed {
                    old: path,
                    new: new_path,
                    result,
                });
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
        let busy = Rc::clone(&fs_busy);
        ui.on_save_direct_requested(move || {
            if busy.get() || editor.borrow().is_busy() || editor.borrow().is_readonly_document() {
                return;
            }
            let Some(ui) = weak.upgrade() else { return };
            let Some((path, kind)) = current_media.borrow().clone() else {
                return;
            };
            if kind != router::MediaKind::Image || archive::is_archive_path(&path) {
                return;
            }
            if ui.get_animation_active() {
                ui.invoke_save_requested();
                return;
            }
            if ui.get_overwrite_dont_ask() {
                ui.invoke_overwrite_confirm(true);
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
        let pending = Rc::clone(&thumb_in_flight);
        ui.on_overwrite_confirm(move |dont_ask| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_overwrite_open(false);
            if editor.borrow().is_readonly_document() {
                return;
            }
            if dont_ask {
                ui.set_overwrite_dont_ask(true);
            }
            // Кэш предзагрузки и миниатюра устареют после записи на диск.
            if let Some((path, _)) = current_media.borrow().as_ref() {
                prefetch_cache.invalidate(path);
                pending.borrow_mut().remove(path);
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
                    ui.set_status_text("Не удалось скопировать в буфер обмена".into());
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
        let scan_pending = Rc::clone(&playlist_pending);
        let update: Rc<dyn Fn(i32)> = Rc::new(move |source_index: i32| {
            let Some(ui) = weak_upd.upgrade() else { return };
            let n = match source_index {
                1 => bf_for_update.borrow().len(),
                _ if scan_pending.get() => 0,
                _ => pl_for_update
                    .borrow()
                    .items()
                    .iter()
                    .filter(|m| m.kind == router::MediaKind::Image)
                    .count(),
            };
            ui.set_batch_file_count(n as i32);
        });
        ui.on_batch_refresh({
            let weak = weak.clone();
            let update = update.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    update(ui.get_batch_source_index());
                }
            }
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
                if batch_busy.get() || editor.borrow().is_readonly_document() {
                    return;
                }
                let source = ui.get_batch_source_index();
                update(source);
                if ui.get_batch_file_count() == 0 {
                    return;
                }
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
                if let Some(dir) = dialog::pick_dir("Целевая папка пакетной обработки")
                {
                    ui.set_batch_out_dir(dir.display().to_string().into());
                }
            }
        });
    }

    {
        let options = ui.global::<Options>();
        let profile = profile.clone();
        let player = player.clone();
        let weak = ui.as_weak();
        options.on_preference(move |id, value| {
            let Some(ui) = weak.upgrade() else { return };
            match id.as_str() {
                "fixed-opening-volume" => {
                    profile.change(|p| {
                        p.fixed_opening_volume = value == 1;
                        if !p.fixed_opening_volume {
                            p.volume = player.borrow().volume();
                        }
                    });
                    ui.global::<Options>().set_fixed_opening_volume(value == 1);
                }
                "opening-volume" => {
                    let percent = value.clamp(0, 100);
                    profile.change(|p| p.opening_volume = percent as f32 / 100.0);
                    ui.global::<Options>().set_opening_volume(percent);
                }
                "ui-scale" => {
                    let scale = value.clamp(0, 3);
                    profile.change(|p| p.ui_scale = scale as u8);
                    ui.global::<Design>().set_zoom_index(scale);
                }
                "filmstrip" => ui.invoke_filmstrip_toggle(),
                "background" => {
                    let color = profile.read().bg_color.clone();
                    ui.invoke_bg_mode_changed(value, color.into());
                }
                "slideshow" => ui.invoke_slideshow_interval_changed(value),
                _ => profile.privacy(&ui, id.as_str(), value),
            }
        });
    }
    {
        let profile = profile.clone();
        let open = open_path.clone();
        let weak = ui.as_weak();
        ui.global::<Options>().on_recent(move |index, op| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = profile.recent(index, op) {
                ui.set_settings_open(false);
                open(path);
            } else {
                profile.project(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let profile = profile.clone();
        let editor = editor.clone();
        let playlist = playlist.clone();
        let player = player.clone();
        let video_prefs = video_prefs.clone();
        let pause = pause_slideshow.clone();
        ui.global::<Options>().on_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            profile.reset(&ui);
            profile.read().apply_video();
            input::refresh(&ui, &profile);
            pause();
            image_preferences::restore(&ui, &profile, &editor);
            restore_audio(&ui, &profile, &player, &playlist);
            audio_summary(&ui, &player.borrow());
            if ui.get_media_mode() == 2 {
                ui.invoke_output_selected(0);
            }
            ui.set_frameless(profile.read().frameless);
            ui.invoke_no_frame_changed(ui.get_frameless());
            ui.set_overlay_hud(profile.read().overlay);
            reload_resources();
            refresh_settings_panel(&ui, &video_prefs.borrow());
            ui.window().request_redraw();
        });
    }
    ui.show()?;
    #[cfg(windows)]
    let updates = updates::install(&ui, profile.clone(), can_leave.clone());
    #[cfg(windows)]
    associations::install(&ui);
    #[cfg(any(windows, target_os = "linux"))]
    transport::install(
        &ui,
        image_generation.clone(),
        current_media.clone(),
        playlist.clone(),
        fs_busy.clone(),
        first_frame.clone(),
    );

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
    let open_path_drop = collection::drop_handler(open_files);
    let wake_hud_mouse = Rc::clone(&wake_hud);
    let eyedropper_ui = ui.as_weak();
    let eyedropper_editor = Rc::clone(&editor);
    let window_profile = profile.clone();
    let input_gapless_fence = gapless_fence.clone();
    ui.window().on_winit_window_event(move |slint_window, event| {
        // Cancel or reconcile before Slint dispatches input to transport,
        // queue, editor, DSP, device and modal actions.
        if matches!(event, winit::event::WindowEvent::MouseInput {..}
                | winit::event::WindowEvent::KeyboardInput {..}
                | winit::event::WindowEvent::MouseWheel {..}
                | winit::event::WindowEvent::Touch(_)
                | winit::event::WindowEvent::DroppedFile(_)
                | winit::event::WindowEvent::CloseRequested)
        { fence_gapless(&input_gapless_fence); }
        match event {
            #[cfg(windows)]
            winit::event::WindowEvent::Focused(true) => {
                if let Some(ui) = eyedropper_ui.upgrade() {
                    associations::refresh(&ui);
                }
            }
            winit::event::WindowEvent::RedrawRequested => {
                if !flag.get() {
                    flag.set(true);
                    // Slint can defer native window creation until the event loop.
                    // Restore once, when winit can supply the actual target monitor.
                    if let Some(ui) = eyedropper_ui.upgrade() {
                        window_profile.restore_window(&ui);
                        #[cfg(any(windows, target_os = "linux"))]
                        if matches!(ui.get_media_mode(), 2 | 3) {
                            // Refresh after the first draw, outside the winit borrow.
                            let _ = ui.as_weak().upgrade_in_event_loop(|ui| {
                                ui.invoke_transport_refresh(true);
                            });
                        }
                    }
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
                if eyedropper_ui.upgrade().is_none_or(|ui| ui.get_source_dialog_open()) {
                    return EventResult::PreventDefault;
                }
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
    // ---- CLI-аргумент: путь к медиафайлу ----
    if let Some(path) = cli_arg.clone() {
        if early_decode {
            // Изображение уже декодируется с t=0 (параллельно окну/GL):
            // повторный spawn_decode не нужен - только UI-состояние и взвод
            // таймера опроса результата.
            start_poll();
            show_image_ui(&path);
            poll();
        } else {
            open_resolved(path, cli_kind);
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
            "playlists" => ui
                .global::<SavedLists>()
                .invoke_action("open".into(), 0, "".into()),
            "media-lists" => {
                ui.global::<SavedLists>()
                    .invoke_action("open-media".into(), 0, "".into())
            }
            "collection" => {
                let panel = ui.global::<Collection>();
                panel.set_opened(true);
                panel.invoke_project(0, false);
            }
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
            "tracks" | "tracks_covers" => {
                let covers = panel == "tracks_covers";
                ui.set_audio_list_open(true);
                if covers {
                    ui.set_audio_list_mode(1);
                }
                // Синхронизация сразу (скан плейлиста мог прийти ДО установки
                // флага - гонка с drain'ом в audio_poll); заявки метаданных -
                // как при открытии через тумблер.
                sync_audio_list(&ui, &playlist, &track_metas);
                if request_track_meta(
                    &playlist,
                    &track_metas,
                    &track_meta_in_flight,
                    &track_meta_pending,
                    &track_jobs_tx,
                ) > 0
                {
                    start_aux();
                }
                tracing::info!(target: "app", covers, "KOMA_PANEL=tracks: панель «Треки» на старте");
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
                if early_decode && let Some(path) = cli_arg.as_ref() {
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
            "volume" => {
                ui.set_audio_vol_open(true);
                tracing::info!(target: "app", "KOMA_PANEL=volume: поповер громкости аудио");
            }
            "speed" => {
                ui.set_audio_speed_open(true);
                tracing::info!(target: "app", "KOMA_PANEL=speed: поповер скорости аудио");
            }
            "eq" => {
                ui.set_audio_eq_open(true);
                tracing::info!(target: "app", "KOMA_PANEL=eq: 10-полосный эквалайзер");
            }
            "edit" => {
                ui.set_audio_edit_open(true);
                let dur = ui.get_duration_sec() as f64;
                let dur = if dur > 0.0 { dur } else { 10.0 };
                let initial = audio::edit::AudioEditState {
                    trim_start_sec: 0.0,
                    trim_end_sec: dur,
                    fade_in_sec: 0.0,
                    fade_out_sec: 0.0,
                    gain_db: 0.0,
                    include_eq_and_speed: false,
                };
                *audio_edit_history.borrow_mut() = audio::edit::AudioEditHistory::new(initial);
                sync_audio_edit_ui(&ui, &audio_edit_history.borrow(), dur);
                tracing::info!(target: "app", "KOMA_PANEL=edit: редактор аудио Trim/Fade");
            }
            "tags" => ui.invoke_audio_toggle_tags(),
            "export" => {
                ui.invoke_audio_edit_open_export();
                tracing::info!(target: "app", "KOMA_PANEL=export: окно экспорта аудио");
            }
            "viz" => {
                ui.set_audio_viz_open(true);
                player.borrow().set_visualizer_enabled(true);
                run_start_viz(&start_viz_slot);
                tracing::info!(target: "app", "KOMA_PANEL=viz: спектроанализатор");
            }
            "zoom" | "cover_zoom" => {
                ui.set_audio_cover_zoomed(true);
                tracing::info!(target: "app", "KOMA_PANEL=zoom: увеличенная обложка аудио");
            }
            // Панели видео-режима (проверка вёрстки поверх кадра; HUD видим).
            "stats" if ui.get_has_video() => ui.set_video_stats_open(true),
            "chapters" if ui.get_has_video() && ui.get_chapter_labels().row_count() != 0 => {
                ui.set_chapters_open(true)
            }
            "video_speed" => {
                ui.set_video_speed_open(true);
                tracing::info!(target: "app", "KOMA_PANEL=video_speed: поповер скорости видео");
            }
            "video_geo" => {
                ui.set_video_geo_open(true);
                tracing::info!(target: "app", "KOMA_PANEL=video_geo: поповер геометрии видео");
            }
            "video_color" => {
                ui.set_video_color_open(true);
                tracing::info!(target: "app", "KOMA_PANEL=video_color: панель цвета видео");
            }
            "video_crop" => {
                // Режим кропа: рамка — весь кадр (геометрия считается по
                // метаданным, без ожидания отрисовки; окно видео по желанию).
                ui.set_video_speed_open(false);
                ui.set_video_geo_open(false);
                ui.set_video_color_open(false);
                ui.set_video_zoom_open(false);
                ui.set_video_crop_open(true);
                *video_crop_editing.borrow_mut() = None;
                video_crop_ratio.set(0);
                ui.set_video_crop_ratio_index(0);
                sync_video_edits(&ui, &renderer, &video_history);
                sync_video_crop_ui(&ui, &player, &video_history, &video_crop_editing);
                tracing::info!(target: "app", "KOMA_PANEL=video_crop: кроп-оверлей видео");
            }
            "settings" => {
                if let Ok(page) = std::env::var("KOMA_SETTINGS_PAGE")
                    && let Ok(i) = page.parse::<i32>()
                {
                    ui.global::<Options>().set_page(i.clamp(0, 8));
                }
                ui.invoke_settings_toggle();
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
                            refresh_info_panel(
                                &ui,
                                &renderer,
                                &player,
                                &current_media,
                                &audio_info,
                                &gps_slot,
                            );
                            ui.set_info_open(true);
                        },
                    );
                }
                tracing::info!(target: "app", "KOMA_PANEL=info: панель характеристик на старте");
            }
            _ => {}
        }
    }

    // ---- Диагностический env-хук: KOMA_VIDEO_EDITS ----
    // Стек правок видео на старте (проверка GPU-пассов без ввода):
    // "rot=1,flip_h,aspect=4,crop=0.1,0.1,0.7,0.75,br=0.1,con=1.2,sat=1.3,
    //  gam=1.1,exp=0.3,temp=0.4,tint=-0.2,sharp=0.8" (поворот/флипы/аспект/
    //  кроп в нормированных координатах/цветовые поля 0..1 слайдера).
    if let Some(spec) = std::env::var("KOMA_VIDEO_EDITS")
        .ok()
        .filter(|s| !s.is_empty())
    {
        let mut edits = VideoEdits::default();
        let mut crop_fields = Vec::new();
        for token in spec.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            let (key, val) = token.split_once('=').unwrap_or((token, ""));
            match key {
                "rot" => edits.quarter_turns = val.parse::<u8>().unwrap_or(0) % 4,
                "flip_h" => edits.flip_h = true,
                "flip_v" => edits.flip_v = true,
                "aspect" => {
                    edits.aspect = video_tools::AspectMode::from_index(val.parse().unwrap_or(0))
                }
                // Формат "crop=x0:y0:x1:y1" (двоеточия — запятые заняты
                // разделителем токенов).
                "crop" => {
                    crop_fields.extend(val.split(':').filter_map(|v| v.trim().parse::<f32>().ok()))
                }
                "br" => {
                    video_tools::set_color_field(&mut edits.color, 0, val.parse().unwrap_or(0.5))
                }
                "con" => {
                    video_tools::set_color_field(&mut edits.color, 1, val.parse().unwrap_or(0.27))
                }
                "sat" => {
                    video_tools::set_color_field(&mut edits.color, 2, val.parse().unwrap_or(0.333))
                }
                "gam" => {
                    video_tools::set_color_field(&mut edits.color, 3, val.parse().unwrap_or(0.2))
                }
                "exp" => {
                    video_tools::set_color_field(&mut edits.color, 4, val.parse().unwrap_or(0.5))
                }
                "temp" => {
                    video_tools::set_color_field(&mut edits.color, 5, val.parse().unwrap_or(0.5))
                }
                "tint" => {
                    video_tools::set_color_field(&mut edits.color, 6, val.parse().unwrap_or(0.5))
                }
                "sharp" => {
                    video_tools::set_color_field(&mut edits.color, 7, val.parse().unwrap_or(0.0))
                }
                "shadows" => {
                    video_tools::set_color_field(&mut edits.color, 8, val.parse().unwrap_or(0.5))
                }
                "highlights" => {
                    video_tools::set_color_field(&mut edits.color, 9, val.parse().unwrap_or(0.5))
                }
                "vignette" => {
                    video_tools::set_color_field(&mut edits.color, 10, val.parse().unwrap_or(0.5))
                }
                "sepia" => {
                    video_tools::set_color_field(&mut edits.color, 11, val.parse().unwrap_or(0.0))
                }
                _ => {}
            }
        }
        if crop_fields.len() == 4 {
            let (x0, y0, x1, y1) = (
                crop_fields[0],
                crop_fields[1],
                crop_fields[2],
                crop_fields[3],
            );
            if x1 > x0 && y1 > y0 {
                edits.crop = Some(video_tools::CropRect::new(
                    x0.clamp(0.0, 1.0),
                    y0.clamp(0.0, 1.0),
                    x1.clamp(0.0, 1.0),
                    y1.clamp(0.0, 1.0),
                ));
            }
        }
        video_history.borrow_mut().push_state(edits.clone());
        sync_video_edits(&ui, &renderer, &video_history);
        tracing::info!(target: "app", spec, "KOMA_VIDEO_EDITS: правки видео на старте");
    }

    if std::env::var("KOMA_PANEL").as_deref() == Ok("video_export") && ui.get_has_video() {
        ui.global::<ExportPanel>().invoke_open_panel();
    }

    // ---- Диагностический env-хук: KOMA_VIDEO_SPEED=0.25..4.0 ----
    // Скорость воспроизведения на старте (проверка WSOLA/ресемпла и
    // деления wall_delay без ввода; тулбар/поповер отражают значение).
    if let Ok(spec) = std::env::var("KOMA_VIDEO_SPEED")
        && let Ok(spd) = spec.trim().parse::<f32>()
    {
        set_speed(&ui, &player.borrow(), spd);
        let spd = player.borrow().speed();
        tracing::info!(target: "app", speed = spd, "KOMA_VIDEO_SPEED");
    }

    // ---- Диагностический env-хук: KOMA_DIAG=narrow - узкая компоновка ----
    if std::env::var("KOMA_DIAG").as_deref() == Ok("narrow") {
        ui.set_diag_narrow(true);
        tracing::info!(target: "app", "KOMA_DIAG=narrow: узкая компоновка цвета");
    }

    if let Ok(tip) = std::env::var("KOMA_TOOLTIP") {
        ui.set_diag_tooltip(tip.into());
    }

    // ---- Диагностический env-хук: KOMA_WIN=WxH - размер окна (лог. px) ----
    // Применяется дважды: до показа и после (часть композиторов игнорирует
    // размер до map). Часть композиторов (тайлинг) может не применяет вообще.
    if let Ok(spec) = std::env::var("KOMA_WIN")
        && let Some((w, h)) = spec
            .split_once('x')
            .and_then(|(a, b)| Some((a.trim().parse::<f32>().ok()?, b.trim().parse::<f32>().ok()?)))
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
        let quality = parts
            .get(2)
            .and_then(|q| q.parse::<u8>().ok())
            .unwrap_or(90);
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
    if let Some(spec) = std::env::var("KOMA_FS")
        .ok()
        .filter(|s| s.starts_with("rename:"))
    {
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

    prof::mark("ui: entering event loop");
    let result = ui.run();
    drop(preview);
    export.shutdown();
    profile.checkpoint(player.borrow().position_us());
    player.borrow_mut().stop();
    #[cfg(not(windows))]
    profile.finish();
    #[cfg(windows)]
    {
        let saved = profile.finish();
        updates.finish(&profile, saved && result.is_ok() && accepted_exit.get());
    }
    result?;
    Ok(())
}
