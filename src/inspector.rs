//! Build the inspector and clipboard projection only when requested.
use super::*;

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

pub(crate) fn decoder_status(v: &media::video_dec::VideoInfo, hw: bool, shown: bool) -> String {
    if !shown {
        "ожидание кадра".to_owned()
    } else if v.system_decoder {
        "Windows Media Foundation (кадры в ОЗУ)".to_owned()
    } else if !hw && v.hw_requested {
        "Software (переход с HW)".to_owned()
    } else {
        hw_status(hw)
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
                let model = if img.channels.is_empty() {
                    "неизвестна"
                } else {
                    &img.channels
                };
                rows.push(info_row(
                    "Цветовая модель",
                    format!(
                        "{model}, альфа-канал: {}",
                        if img.alpha { "есть" } else { "нет" }
                    ),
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
                if !img
                    .exif
                    .iter()
                    .any(|(l, _)| l == "Камера" || l == "Модель камеры")
                {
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
                rows.push(info_row(
                    "Частота дискретизации",
                    format!("{} Гц", a.sample_rate),
                ));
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
            rows.push(info_header("Контейнер и файл"));
            rows.push(info_row("Файл", file_name));
            rows.push(info_row("Путь", path.display().to_string()));
            if let Some(v) = video {
                if let Some(size) = v.file_bytes {
                    rows.push(info_row("Размер файла", fmt_size(size)));
                }
                if !v.container.is_empty() {
                    rows.push(info_row("Контейнер", v.container.clone()));
                }
                if let Some(dur) = v.duration_us {
                    rows.push(info_row("Длительность", fmt_time(dur)));
                }
                rows.push(info_row("Битрейт", fmt_bitrate(v.bitrate_bps)));

                // ---- Видеопоток: кодек/профиль, разрешение, цвет, HDR, HW ----
                rows.push(info_header("Видеопоток"));
                if !v.vcodec.is_empty() {
                    rows.push(info_row("Кодек", v.vcodec.clone()));
                }
                if !v.profile.is_empty() {
                    rows.push(info_row("Профиль", v.profile.clone()));
                }
                if v.level > 0 {
                    rows.push(info_row("Уровень (FFmpeg)", v.level.to_string()));
                }
                rows.push(info_row(
                    "Разрешение",
                    format!("{} × {} px", v.width, v.height),
                ));
                let (sar, dar) = video_aspect(v.width, v.height, v.sar, v.rotation_deg);
                rows.push(info_row("SAR", sar));
                rows.push(info_row("DAR с поворотом", dar));
                if v.rotation_deg.is_finite() {
                    rows.push(info_row("Поворот", format!("{:.1}°", v.rotation_deg)));
                }
                if v.fps > 0.0 {
                    rows.push(info_row("Оценка частоты", format!("{:.3} FPS", v.fps)));
                }
                rows.push(info_row("Формат потока", tag(&v.pix_fmt)));
                if v.bit_depth > 0 {
                    rows.push(info_row("Глубина", format!("{} бит", v.bit_depth)));
                }
                rows.push(info_row(
                    "Формат кадра",
                    shown_pix_fmt.as_deref().unwrap_or("ожидание кадра"),
                ));
                if let Some(hw) = video_hw {
                    let status = decoder_status(&v, hw, shown_pix_fmt.is_some());
                    rows.push(info_row("Декодирование", status));
                }
                rows.push(info_header("Цвет потока"));
                rows.push(info_row("Матрица", tag(&v.matrix)));
                rows.push(info_row("Первичные цвета", tag(&v.primaries)));
                rows.push(info_row("Передача", transfer_label(&v.transfer)));
                rows.push(info_row("Диапазон", tag(&v.range)));
                rows.push(info_row("Размещение цветности", tag(&v.chroma)));
                rows.push(info_row("HDR-метаданные", v.hdr_meta.clone()));
                rows.push(info_row("Цель вывода", "SDR · BT.709 / sRGB"));
                rows.push(info_header("Выбор дорожек"));
                rows.push(info_row(
                    "Аудио",
                    v.audio_index
                        .map_or_else(|| "нет".to_string(), |i| format!("#{i}")),
                ));
                let source = v
                    .external_name
                    .as_ref()
                    .map(|name| format!("Файл · {name}"))
                    .or_else(|| v.sub_index.map(|i| format!("Встроенные · #{i}")))
                    .unwrap_or_else(|| "нет".to_string());
                rows.push(info_row("Субтитры", source));
                rows.push(info_row(
                    "Режим",
                    match settings::global().sub_mode() {
                        settings::SubMode::FullAss => "ASS",
                        settings::SubMode::SimplifiedAss => "Упрощённый ASS",
                        settings::SubMode::PlainText => "Текст",
                        settings::SubMode::Off => "Выкл.",
                    },
                ));

                // ---- Списки дорожек: аудио и субтитры (тип ASS/SRT/PGS) ----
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
                            rows.push(info_row(format!("Дорожка {}", s.index), sub_track_desc(s)));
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
    if !s.layout.is_empty() {
        parts.push(s.layout.clone());
    }
    if s.bitrate_bps.is_some() {
        parts.push(fmt_bitrate(s.bitrate_bps));
    }
    if s.is_default {
        parts.push("по умолч.".into());
    }
    if s.is_forced {
        parts.push("принуд.".into());
    }
    if parts.is_empty() {
        format!("поток {}", s.index)
    } else {
        parts.join(" · ")
    }
}

fn tag(value: &str) -> &str {
    if value.is_empty() {
        "не указано"
    } else {
        value
    }
}

fn transfer_label(transfer: &str) -> &str {
    match transfer {
        "smpte2084" => "HDR · PQ (SMPTE ST 2084)",
        "arib-std-b67" => "HDR · HLG (ARIB STD-B67)",
        other => tag(other),
    }
}

fn video_aspect(w: u32, h: u32, sar: f32, degrees: f64) -> (String, String) {
    let known = sar > 0.0 && sar.is_finite();
    let width = (w as f64 * if known { sar as f64 } else { 1.0 }).round() as u32;
    let dar = if video_tools::meta_quarters(degrees) % 2 == 1 {
        aspect_ratio_str(h, width)
    } else {
        aspect_ratio_str(width, h)
    };
    if known {
        (format!("{sar:.4}"), dar)
    } else {
        ("не указано".into(), format!("{dar} при SAR 1:1"))
    }
}

#[test]
fn inspector_distinguishes_transfer_and_rotated_display_aspect() {
    assert_eq!(transfer_label(""), "не указано");
    assert_eq!(transfer_label("bt2020-10"), "bt2020-10");
    assert!(transfer_label("smpte2084").contains("PQ"));
    assert!(transfer_label("arib-std-b67").contains("HLG"));
    assert_eq!(video_aspect(720, 576, 16.0 / 15.0, 90.0).1, "3:4");
    assert!(video_aspect(1920, 1080, 0.0, 0.0).1.contains("при SAR"));
}

/// Описание субтитровой дорожки: тип (ASS/SRT/PGS/…), язык, название.
fn sub_track_desc(s: &media::video_dec::StreamInfo) -> String {
    let kind = match s.codec.as_str() {
        "ass" | "ssa" => "ASS",
        "subrip" => "SRT",
        "mov_text" => "MOV_TEXT",
        "hdmv_pgs_subtitle" => "PGS",
        "dvd_subtitle" => "VOB",
        _ => "",
    };
    let mut parts = Vec::new();
    if !kind.is_empty() {
        parts.push(kind.to_string());
    }
    if !s.language.is_empty() {
        parts.push(format!("[{}]", s.language));
    }
    if !s.codec.is_empty() && kind.is_empty() {
        parts.push(s.codec.clone());
    }
    if !s.title.is_empty() {
        parts.push(s.title.clone());
    }
    if s.is_default {
        parts.push("по умолч.".into());
    }
    if s.is_forced {
        parts.push("принуд.".into());
    }
    if parts.is_empty() {
        format!("поток {}", s.index)
    } else {
        parts.join(" · ")
    }
}

/// Панель «ⓘ» -> плоский текст для буфера обмена («подпись: значение»,
/// секции отдельными строками, перед секцией пустая строка).
pub(super) fn info_rows_to_text(rows: &[InfoRow]) -> String {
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
pub(super) fn refresh_info_panel(
    ui: &MainWindow,
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    current_media: &CurrentMedia,
    audio_info: &AudioInfoSlot,
    gps_slot: &Rc<RefCell<Option<media::exif::GpsCoords>>>,
) {
    let Some((path, kind)) = current_media.borrow().clone() else {
        return;
    };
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
