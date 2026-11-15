//! Видео-пасс: декодированные `AVFrame` из очереди [`FrameMsg`] загружаются
//! в `libplacebo` и рендерятся под UI (underlay).
//!
//! Системный libplacebo собран БЕЗ libav-поддержки (нет `pl_map_avframe`),
//! поэтому `AVFrame` -> `pl_frame` маппится вручную: планы загружаются через
//! `pl_upload_plane` (раскладка пиксельного формата — [`plane_specs`]),
//! колорметрия и HDR-метаданные (MasteringDisplay/ContentLight side data)
//! переносятся из полей `AVFrame` в `pl_color_repr`/`pl_color_space`.
//! Рендер — `pl_render_image` с дефолтными параметрами (`pl_render_default_params`
//! через `extern static`): YUV->RGB, HDR tone mapping в SDR, дебандинг и
//! дизеринг включены дефолтами libplacebo.
//!
//! Синхронизация A/V (audio-master): в `BeforeRendering` голова очереди
//! сравнивается с `AudioClock::position_us()`; ранний кадр ждёт на экране в
//! текущем состоянии, опоздавшие кадры (> [`LATE_DROP_US`] при наличии
//! следующего) отбрасываются. Без аудиопотока в файле часы ведёт сам пасс
//! (системные `Instant`-часы). На паузе новых перерисовок не запрашивается,
//! текущий кадр остаётся отрисованным.

use core::ffi::{c_char, c_int, c_uint, c_void};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};
use ffmpeg_sys_next as av;
use glow::HasContext;

use super::context::{CLEAR_COLOR, PlaceboContext};
use super::gl_state::GlStateGuard;
use super::placebo;
use crate::audio::clock::AudioClock;
use crate::media::subtitles::{SubBitmap, SubtitleEngine};
use crate::media::video_dec::{ExternalSub, FrameMsg, SubEvent, VideoFrame, VideoInfo};
use crate::settings::{self, Quality, SubMode};

/// `GL_RGBA8` — внутренний формат target-обёртки (см. `pl_opengl_wrap_params`).
const GL_RGBA8: c_int = 0x8058;

/// Допуск раннего показа: кадр с PTS до clock+SLACK считается «на время».
const EARLY_SLACK_US: u64 = 1_000;
/// Опоздание, при котором кадр отбрасывается при наличии следующего.
const LATE_DROP_US: u64 = 20_000;
/// Опоздание головы очереди, при котором пауза рендера считается сбоем
/// (больше порога вмешиваются штатные паузы VFR-видео: голова ждёт своего
/// PTS, часы идут — опоздание исчисляется миллисекундами).
const LATE_WARN_US: u64 = 50_000;
/// Отрисовка дольше этого порога — BeforeRendering съедает кадровые
/// интервалы (тот же порог, что у лога «отрисовка затянулась»).
const SLOW_RENDER_MS: u64 = 25;
/// Период лога пропущенных кадров (сумма) — чтобы не заваливать журнал.
const DROP_LOG_EVERY: u64 = 30;
/// Лимит буфера показа на UI-стороне (страховка от потока кадров).
const REORDER_CAP: usize = 12;
/// Запас показа по времени: pull не выгребает из канала кадры дальше этого
/// запаса от часов. Декодер (в разы быстрее реального времени) иначе
/// переполнял буфер, а вытеснение убирало САМЫЙ РАННИЙ (ближайший к показу)
/// кадр — голова становилась «будущей», и видео замирало, пока часы
/// догоняли убежавшую очередь, затем шёл рывок на несколько секунд.
const LOOKAHEAD_US: u64 = 250_000;
/// Максимальная сторона атласа субтитров (R8, байт/пиксель: 16 МБ).
const ATLAS_MAX: i32 = 4096;
/// Гейт старта: часы не пускаются до готовности первого кадра, но неисправный
/// поток не должен морозить воспроизведение навсегда — страховочный таймаут.
const GATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Период телеметрии рендера (каждый N-й отрисованный кадр).
const RENDER_LOG_EVERY: u64 = 120;

// C-глобалы libplacebo (пресеты рендера). В биндинги bindgen не попали
// (allowlist `PL_.*` — верхний регистр), объявляем вручную; символы проверены
// в libplacebo.so (nm: pl_render_default_params/pl_render_fast_params/
// pl_render_high_quality_params).
unsafe extern "C" {
    static pl_render_default_params: placebo::pl_render_params;
    static pl_render_fast_params: placebo::pl_render_params;
    static pl_render_high_quality_params: placebo::pl_render_params;
}

/// Источник кадров (хэндлы видеосессии, перенаправленные из main.rs).
pub struct VideoSource {
    pub frame_rx: Receiver<FrameMsg>,
    pub serial: Arc<AtomicU64>,
    pub clock: Arc<AudioClock>,
    /// Есть ли аудиопоток (иначе часы ведёт VideoPass через `Instant`).
    pub has_audio_stream: bool,
    pub info: VideoInfo,
    /// Флаг конца видео (из сессии).
    pub ended: Arc<std::sync::atomic::AtomicBool>,
    /// Путь файла (для логов).
    pub path: PathBuf,
}

/// Загруженный кадр (текстуры планов живут в кэше [`VideoPass::tex_cache`]).
struct Current {
    frame: VideoFrame,
}

/// Контейнер оверлеев субтитров текущего кадра: атлас-текстура R8 + части.
/// Все векторы держат память, на которую ссылаются `pl_overlay` при вызове
/// `pl_render_image`.
struct SubOverlays {
    /// R8-атлас (упакованные альфа-битмапы libass).
    atlas: placebo::pl_tex,
    /// Размер атласа (пересоздание только при смене).
    atlas_w: i32,
    atlas_h: i32,
    /// Части (source-прямоугольники в атласе + позиции в кадре).
    parts: Vec<placebo::pl_overlay_part>,
    /// Оверлеи (по одному на битмап libass).
    overlays: Vec<placebo::pl_overlay>,
}

/// Состояние субтитрового слоя.
struct Subtitles {
    engine: SubtitleEngine,
    /// Канал декодированных событий (демультиплексор -> рендер).
    events: Receiver<SubEvent>,
    /// Загруженные оверлеи текущего кадра.
    overlays: Option<SubOverlays>,
    /// CPU-буфер атласа (переиспользуется между кадрами).
    atlas_buf: Vec<u8>,
    /// Чистый текст текущего кадра (PlainText, для Slint UI).
    plain_text: Option<String>,
}

/// Спецификация плана пиксельного формата (для `pl_plane_data`).
struct PlaneSpec {
    /// Сдвиг размера плана (0 = полный, 1 = полсубдискретизации).
    w_shift: u32,
    h_shift: u32,
    /// Число компонентов плана.
    components: usize,
    /// Соответствие компонентов каналов RGBA (R=0, G=1, B=2).
    map: [c_int; 4],
    /// Байт на пиксель (на компонент при interleaved).
    pixel_stride: usize,
    /// Бит на компонент (8 или 16).
    bits: usize,
}

/// Возвращает раскладку планов пиксельного формата (None — не поддержан).
fn layout_for(pixfmt: av::AVPixelFormat) -> Option<Layout> {
    use av::AVPixelFormat as P;
    let layout = |planes: Vec<PlaneSpec>| Some(Layout { planes });
    match pixfmt {
        P::AV_PIX_FMT_YUV420P | P::AV_PIX_FMT_YUVJ420P => layout(vec![
            full(1, 8, 0), half(1, 8, 1), half(1, 8, 2),
        ]),
        P::AV_PIX_FMT_YUV422P | P::AV_PIX_FMT_YUVJ422P => layout(vec![
            full(1, 8, 0), PlaneSpec { w_shift: 1, h_shift: 0, ..half(1, 8, 1) },
            PlaneSpec { w_shift: 1, h_shift: 0, ..half(1, 8, 2) },
        ]),
        P::AV_PIX_FMT_YUV444P | P::AV_PIX_FMT_YUVJ444P => layout(vec![
            full(1, 8, 0), full(1, 8, 1), full(1, 8, 2),
        ]),
        P::AV_PIX_FMT_NV12 => layout(vec![
            full(1, 8, 0),
            // interleaved CbCr: один план с двумя компонентами.
            PlaneSpec { w_shift: 1, h_shift: 1, components: 2, map: [1, 2, 0, 0], pixel_stride: 2, bits: 8 },
        ]),
        P::AV_PIX_FMT_NV21 => layout(vec![
            full(1, 8, 0),
            PlaneSpec { w_shift: 1, h_shift: 1, components: 2, map: [2, 1, 0, 0], pixel_stride: 2, bits: 8 },
        ]),
        P::AV_PIX_FMT_YUV420P10LE | P::AV_PIX_FMT_YUV420P16LE => layout(vec![
            full(2, 16, 0), half(2, 16, 1), half(2, 16, 2),
        ]),
        P::AV_PIX_FMT_YUV422P10LE | P::AV_PIX_FMT_YUV422P16LE => layout(vec![
            full(2, 16, 0),
            PlaneSpec { w_shift: 1, h_shift: 0, ..half(2, 16, 1) },
            PlaneSpec { w_shift: 1, h_shift: 0, ..half(2, 16, 2) },
        ]),
        P::AV_PIX_FMT_YUV444P10LE | P::AV_PIX_FMT_YUV444P16LE => layout(vec![
            full(2, 16, 0), full(2, 16, 1), full(2, 16, 2),
        ]),
        P::AV_PIX_FMT_P010LE | P::AV_PIX_FMT_P016LE => layout(vec![
            full(2, 16, 0),
            PlaneSpec { w_shift: 1, h_shift: 1, components: 2, map: [1, 2, 0, 0], pixel_stride: 2, bits: 16 },
        ]),
        P::AV_PIX_FMT_GBRP | P::AV_PIX_FMT_GBRP10LE | P::AV_PIX_FMT_GBRP16LE => layout(vec![
            full(1, 8, 1), full(1, 8, 2), full(1, 8, 0), // порядок планов G, B, R
        ]),
        P::AV_PIX_FMT_RGB24 => layout(vec![full(3, 8, 0).with_components(3)]),
        P::AV_PIX_FMT_BGR24 => layout(vec![PlaneSpec { map: [2, 1, 0, 0], ..full(3, 8, 0).with_components(3) }]),
        P::AV_PIX_FMT_GRAY8 => layout(vec![full(1, 8, 0)]),
        P::AV_PIX_FMT_GRAY16LE => layout(vec![full(2, 16, 0)]),
        _ => None,
    }
}

/// Полный план одиночного компонента (Y).
fn full(pixel_stride: usize, bits: usize, channel: c_int) -> PlaneSpec {
    PlaneSpec {
        w_shift: 0,
        h_shift: 0,
        components: 1,
        map: [channel, 0, 0, 0],
        pixel_stride,
        bits,
    }
}

/// Полусубдискретизированный план одиночного компонента (хрома).
fn half(pixel_stride: usize, bits: usize, channel: c_int) -> PlaneSpec {
    PlaneSpec {
        w_shift: 1,
        h_shift: 1,
        components: 1,
        map: [channel, 0, 0, 0],
        pixel_stride,
        bits,
    }
}

impl PlaneSpec {
    fn with_components(mut self, n: usize) -> Self {
        self.components = n;
        self
    }
}

struct Layout {
    planes: Vec<PlaneSpec>,
}

/// Безопасная конверсия `AVFrame.format` (c_int) в пиксельный формат:
/// перебор поддержанных значений (без transmute произвольных чисел).
pub(crate) fn pixfmt_from_int(v: i32) -> Option<av::AVPixelFormat> {
    use av::AVPixelFormat as P;
    [
        P::AV_PIX_FMT_YUV420P,
        P::AV_PIX_FMT_YUVJ420P,
        P::AV_PIX_FMT_YUV422P,
        P::AV_PIX_FMT_YUVJ422P,
        P::AV_PIX_FMT_YUV444P,
        P::AV_PIX_FMT_YUVJ444P,
        P::AV_PIX_FMT_NV12,
        P::AV_PIX_FMT_NV21,
        P::AV_PIX_FMT_YUV420P10LE,
        P::AV_PIX_FMT_YUV422P10LE,
        P::AV_PIX_FMT_YUV444P10LE,
        P::AV_PIX_FMT_YUV420P16LE,
        P::AV_PIX_FMT_YUV422P16LE,
        P::AV_PIX_FMT_YUV444P16LE,
        P::AV_PIX_FMT_P010LE,
        P::AV_PIX_FMT_P016LE,
        P::AV_PIX_FMT_GBRP,
        P::AV_PIX_FMT_GBRP10LE,
        P::AV_PIX_FMT_GBRP16LE,
        P::AV_PIX_FMT_RGB24,
        P::AV_PIX_FMT_BGR24,
        P::AV_PIX_FMT_GRAY8,
        P::AV_PIX_FMT_GRAY16LE,
    ]
    .into_iter()
    .find(|p| *p as i32 == v)
}

/// Zero-инициализация POD-структур bindgen; обязательные поля заполняются явно.
unsafe fn zeroed<T>() -> T {
    // SAFETY: POD-структуры C ABI из биндингов libplacebo.
    unsafe { core::mem::zeroed() }
}

/// AVFrame -> pl_color_system (конверсия AVCOL_SPC).
fn color_system(spc: av::AVColorSpace, is_yuv: bool) -> placebo::pl_color_system {
    use av::AVColorSpace as S;
    match spc {
        S::AVCOL_SPC_BT709 => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_709,
        S::AVCOL_SPC_BT470BG | S::AVCOL_SPC_SMPTE170M | S::AVCOL_SPC_SMPTE240M => {
            placebo::pl_color_system_PL_COLOR_SYSTEM_BT_601
        }
        S::AVCOL_SPC_BT2020_NCL => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_2020_NC,
        S::AVCOL_SPC_BT2020_CL => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_2020_C,
        S::AVCOL_SPC_RGB => placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
        // Неизвестно: для YUV выбираем по разрешению (HD -> 709, SD -> 601),
        // RGB-планы — RGB.
        _ => {
            if is_yuv {
                placebo::pl_color_system_PL_COLOR_SYSTEM_UNKNOWN
            } else {
                placebo::pl_color_system_PL_COLOR_SYSTEM_RGB
            }
        }
    }
}

/// AVFrame -> pl_color_primaries (конверсия AVCOL_PRI).
fn color_primaries(pri: av::AVColorPrimaries) -> placebo::pl_color_primaries {
    use av::AVColorPrimaries as P;
    match pri {
        P::AVCOL_PRI_BT709 => placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
        P::AVCOL_PRI_BT470BG => placebo::pl_color_primaries_PL_COLOR_PRIM_BT_601_625,
        P::AVCOL_PRI_SMPTE170M | P::AVCOL_PRI_SMPTE240M => {
            placebo::pl_color_primaries_PL_COLOR_PRIM_BT_601_525
        }
        P::AVCOL_PRI_BT2020 => placebo::pl_color_primaries_PL_COLOR_PRIM_BT_2020,
        P::AVCOL_PRI_SMPTE432 | P::AVCOL_PRI_SMPTE431 => {
            placebo::pl_color_primaries_PL_COLOR_PRIM_DCI_P3
        }
        _ => placebo::pl_color_primaries_PL_COLOR_PRIM_UNKNOWN,
    }
}

/// AVFrame -> pl_color_transfer (конверсия AVCOL_TRC). Неизвестный transfer
/// для SDR-видео — BT.1886 (дисплейная гамма, стандартная практика).
fn color_transfer(trc: av::AVColorTransferCharacteristic) -> placebo::pl_color_transfer {
    use av::AVColorTransferCharacteristic as T;
    match trc {
        T::AVCOL_TRC_SMPTE2084 => placebo::pl_color_transfer_PL_COLOR_TRC_PQ,
        T::AVCOL_TRC_ARIB_STD_B67 => placebo::pl_color_transfer_PL_COLOR_TRC_HLG,
        T::AVCOL_TRC_IEC61966_2_1 => placebo::pl_color_transfer_PL_COLOR_TRC_SRGB,
        T::AVCOL_TRC_LINEAR => placebo::pl_color_transfer_PL_COLOR_TRC_LINEAR,
        T::AVCOL_TRC_GAMMA22 => placebo::pl_color_transfer_PL_COLOR_TRC_GAMMA22,
        T::AVCOL_TRC_GAMMA28 => placebo::pl_color_transfer_PL_COLOR_TRC_GAMMA28,
        _ => placebo::pl_color_transfer_PL_COLOR_TRC_BT_1886,
    }
}

/// FFmpeg-структуры HDR-метаданных не попадают в биндинги ffmpeg-sys-next —
/// объявляем локально по системным заголовкам (`libavutil/
/// mastering_display_metadata.h`): layout фиксирован публичным ABI FFmpeg.
#[repr(C)]
struct AvMasteringDisplayMetadata {
    display_primaries: [[av::AVRational; 2]; 3],
    white_point: [av::AVRational; 2],
    min_luminance: av::AVRational,
    max_luminance: av::AVRational,
    has_primaries: c_int,
    has_luminance: c_int,
}

#[repr(C)]
struct AvContentLightMetadata {
    max_cll: c_uint,
    max_fall: c_uint,
}

/// Перенос HDR-метаданных из side data кадра в `pl_hdr_metadata`.
unsafe fn map_hdr_metadata(
    frame: *const av::AVFrame,
    hdr: &mut placebo::pl_hdr_metadata,
) {
    // SAFETY: frame — валидный декодированный кадр; side data читается
    // только на время вызова.
    unsafe {
        let mdm = av::av_frame_get_side_data(
            frame,
            av::AVFrameSideDataType::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA,
        );
        if !mdm.is_null() && (*mdm).size as usize >= core::mem::size_of::<AvMasteringDisplayMetadata>()
            && let Some(m) = ((*mdm).data as *const AvMasteringDisplayMetadata).as_ref()
        {
            if m.has_luminance != 0 && m.max_luminance.den > 0 {
                hdr.max_luma = m.max_luminance.num as f32 / m.max_luminance.den as f32;
                // min_luminance в FFmpeg — 1/10000 кд/м², в libplacebo —
                // доля от 10000 кд/м² ([0..1]).
                if m.min_luminance.den > 0 {
                    hdr.min_luma = m.min_luminance.num as f32 / m.min_luminance.den as f32 / 10_000.0;
                }
            }
            if m.has_primaries != 0 {
                // [primary][xy]: 0=R, 1=G, 2=B; xy: 0=x, 1=y.
                let xy = |p: usize, c: usize| -> f32 {
                    let r = m.display_primaries[p][c];
                    if r.den > 0 {
                        r.num as f32 / r.den as f32
                    } else {
                        0.0
                    }
                };
                let wp = |c: usize| -> f32 {
                    let r = m.white_point[c];
                    if r.den > 0 {
                        r.num as f32 / r.den as f32
                    } else {
                        0.0
                    }
                };
                hdr.prim = placebo::pl_raw_primaries {
                    red: placebo::pl_cie_xy { x: xy(0, 0), y: xy(0, 1) },
                    green: placebo::pl_cie_xy { x: xy(1, 0), y: xy(1, 1) },
                    blue: placebo::pl_cie_xy { x: xy(2, 0), y: xy(2, 1) },
                    white: placebo::pl_cie_xy { x: wp(0), y: wp(1) },
                };
            }
        }

        let clm = av::av_frame_get_side_data(
            frame,
            av::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
        );
        if !clm.is_null() && (*clm).size as usize >= core::mem::size_of::<AvContentLightMetadata>()
            && let Some(c) = ((*clm).data as *const AvContentLightMetadata).as_ref()
        {
            hdr.max_cll = c.max_cll as f32;
            hdr.max_fall = c.max_fall as f32;
        }
    }
}

/// Поворот AVStream (градусы против часовой) -> PL_ROTATION_N.
fn rotation_of(deg: f64) -> c_int {
    let q = ((deg / 90.0).round() as i32).rem_euclid(4);
    match q {
        1 => placebo::PL_ROTATION_90 as i32,
        2 => placebo::PL_ROTATION_180 as i32,
        3 => placebo::PL_ROTATION_270 as i32,
        _ => placebo::PL_ROTATION_0 as i32,
    }
}

/// Видео-пасс. Живёт в `Renderer` (UI-поток), кадры приходят из очереди
/// видеосессии.
pub struct VideoPass {
    source: Option<VideoSource>,
    /// Буфер переупорядочивания кадров (после pull из очереди сессии).
    queue: VecDeque<VideoFrame>,
    current: Option<Current>,
    /// pl_gpu, сохранённый при первой загрузке — для уничтожения в Drop.
    gpu: Option<placebo::pl_gpu>,
    /// Кэш текстур планов текущей геометрии: переиспользуется между кадрами
    /// (пересоздание только при смене формата/размера). Создание/удаление
    /// GL-текстур на каждый кадр — источник дёрганий (mem-manager драйвера).
    tex_cache: Vec<placebo::pl_tex>,
    /// Геометрия кэша: (формат, ширина, высота).
    tex_key: Option<(c_int, u32, u32)>,
    /// PTS последнего показанного кадра (защита от показа более старого
    /// кадра при любой регрессии в очереди — «отмотка» назад).
    last_shown_pts: Option<u64>,
    /// Часы на предыдущей отрисовке (детектор замерших часов —
    /// осушение аудиокольца / остановка cpal).
    last_clock_us: Option<u64>,
    /// Локальные `Instant`-часы для видео без аудиопотока.
    wall_last: Option<Instant>,
    /// Суммарно отброшено кадров (поздних/устаревших) — для лога.
    dropped: u64,
    /// Логирован ли уже первый показ (диагностика запуска).
    first_displayed: bool,
    /// Субтитровый слой (libass + атлас-оверлеи).
    subs: Option<Subtitles>,
    /// Диагностика: номер кадра для дампа (KOMA_SHOT=<N> -> /tmp/koma-shot-N.ppm).
    shot_at: Option<u64>,
    /// Счётчик отрисованных кадров.
    rendered: u64,
    /// Разобранные пользовательские шейдеры (`pl_mpv_user_shader_parse`),
    /// принадлежат текущему gpu.
    user_hooks: Vec<*const placebo::pl_hook>,
    /// ICC-профиль монитора (`pl_icc_open`), применяется к target-кадру.
    icc: Option<placebo::pl_icc_object>,
    /// Гейт старта сессии: `Some(момент старта ожидания)` — часы воспроизве-
    /// дения стоят на паузе до готовности первого видеокадра (иначе
    /// audio-clock уходит вперёд, пока декодер раскачивается, и первые кадры
    /// отбрасываются как «опоздавшие»). Снимается в `render` по первому кадру
    /// текущего поколения или по страховочному таймауту.
    gate: Option<Instant>,
    /// Пауза, запрошенная пользователем (отличается от «часов на паузе»
    /// гейта: снятие гейта не должно расталкивать нарочитую паузу).
    user_pause: bool,
    /// Телеметрия: момент предыдущего `render` (интервалы BeforeRendering).
    last_render: Option<Instant>,
    /// Телеметрия: длительность предыдущей отрисовки (мс) — признак того,
    /// что пауза между `render` объясняется тяжёлым предыдущим кадром.
    last_render_ms: u64,
    /// Фактический пиксельный формат показанного кадра (панель «ⓘ»):
    /// после переноса hw-кадров это NV12/P010, а не «vaapi» из codecpar.
    shown_pix_fmt: Option<String>,
}

impl VideoPass {
    pub fn new() -> Self {
        // Диагностика визуального рендера: KOMA_SHOT=<N> сохраняет N-й кадр.
        let shot_at = std::env::var("KOMA_SHOT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        Self {
            source: None,
            queue: VecDeque::new(),
            current: None,
            gpu: None,
            tex_cache: Vec::new(),
            tex_key: None,
            last_shown_pts: None,
            last_clock_us: None,
            wall_last: None,
            dropped: 0,
            first_displayed: false,
            subs: None,
            shot_at,
            rendered: 0,
            user_hooks: Vec::new(),
            icc: None,
            gate: None,
            user_pause: false,
            last_render: None,
            last_render_ms: 0,
            shown_pix_fmt: None,
        }
    }

    /// Дамп отрисованного кадра в PPM (диагностика; GL-контекст current).
    fn maybe_capture(&self, gl: &glow::Context, vp_w: i32, vp_h: i32) {
        if self.shot_at != Some(self.rendered) || vp_w <= 0 || vp_h <= 0 {
            return;
        }
        // SAFETY: GL-контекст current (BeforeRendering); чтение текущего
        // фреймбуфера сразу после pl_render_image.
        let mut px = vec![0u8; (vp_w * vp_h * 4) as usize];
        unsafe {
            gl.read_pixels(
                0,
                0,
                vp_w,
                vp_h,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut px)),
            );
        }
        // GL origin снизу-слева -> PPM сверху-вниз; RGBA -> RGB.
        let mut rgb = Vec::with_capacity((vp_w * vp_h * 3) as usize);
        for row in (0..vp_h).rev() {
            let base = (row * vp_w * 4) as usize;
            for col in 0..(vp_w * 4) as usize {
                if col % 4 == 3 {
                    continue;
                }
                rgb.push(px[base + col]);
            }
        }
        let path = format!("/tmp/koma-shot-{}.ppm", self.rendered);
        let header = format!("P6\n{vp_w} {vp_h}\n255\n");
        let mut out = header.into_bytes();
        out.extend_from_slice(&rgb);
        match std::fs::write(&path, out) {
            Ok(()) => tracing::info!(target: "video", path = %path, "KOMA_SHOT: кадр сохранён"),
            Err(err) => tracing::warn!(target: "video", error = %err, "KOMA_SHOT: запись не удалась"),
        }
        // Диагностика оверлеев: содержимое атласа + прямоугольники.
        if let Some(subs) = &self.subs
            && let Some(ovl) = &subs.overlays
        {
            let apath = "/tmp/koma-atlas.pgm";
            let ahead = format!("P5\n{} {}\n255\n", ovl.atlas_w, ovl.atlas_h);
            let mut aout = ahead.into_bytes();
            aout.extend_from_slice(&subs.atlas_buf);
            let _ = std::fs::write(apath, aout);
            tracing::info!(
                target: "video",
                overlays = ovl.overlays.len(),
                atlas = format!("{}x{}", ovl.atlas_w, ovl.atlas_h),
                first_part = ?ovl.parts.first().map(|p| (p.dst.x0, p.dst.y0, p.dst.x1, p.dst.y1, p.src.x0, p.src.y0)),
                "KOMA_SHOT: оверлеи"
            );
        }
    }

    /// Подключить источник кадров (новая видеосессия).
    pub fn set_source(&mut self, source: VideoSource) {
        tracing::info!(
            target: "video",
            path = %source.path.display(),
            width = source.info.width,
            height = source.info.height,
            has_audio = source.info.has_audio,
            "VideoPass: источник кадров подключён"
        );
        self.clear();
        self.source = Some(source);
        // Гейт старта: часы пускаются только после первого кадра (render).
        self.gate = Some(Instant::now());
    }

    /// Пауза, запрошенная пользователем (UI): снимая гейт старта, не
    /// расталкиваем нарочитую паузу.
    pub fn on_pause_changed(&mut self, paused: bool) {
        self.user_pause = paused;
    }

    /// Подключить субтитровый слой: вшитые шрифты, заголовок ASS-дорожки
    /// (CodecPrivate), внешний файл и канал событий.
    pub fn set_sub_context(
        &mut self,
        fonts: &[(String, Vec<u8>)],
        sub_extradata: Option<Vec<u8>>,
        external: Option<&ExternalSub>,
        events: Receiver<SubEvent>,
        video_w: u32,
        video_h: u32,
    ) {
        let mut engine = match SubtitleEngine::new() {
            Ok(e) => e,
            Err(err) => {
                tracing::error!(target: "video", error = %err, "libass: инициализация не удалась");
                return;
            }
        };
        engine.register_fonts(fonts);
        engine.set_frame_size(video_w as i32, video_h as i32);
        match external {
            Some(ext) => {
                engine.set_external_file(ext.bytes.clone());
                tracing::info!(target: "video", name = %ext.name, "субтитры: внешний файл подключён");
            }
            None => {
                engine.set_container_track(sub_extradata);
            }
        }
        self.subs = Some(Subtitles {
            engine,
            events,
            overlays: None,
            atlas_buf: Vec::new(),
            plain_text: None,
        });
    }

    /// Перемотка: пересборка трека субтитров (сброс дублей событий,
    /// считанных повторно после отката позиции) и дренаж канала.
    pub fn on_sub_seek(&mut self) {
        let Some(subs) = &mut self.subs else { return };
        while subs.events.try_recv().is_ok() {}
        subs.engine.rebuild();
    }

    /// Чистый текст субтитров текущего кадра (PlainText — для Slint UI).
    pub fn subtitle_text(&self) -> Option<String> {
        self.subs.as_ref().and_then(|s| s.plain_text.clone())
    }

    /// Есть ли активное видео (UI: курсор, таймеры).
    pub fn has_video(&self) -> bool {
        self.source.is_some()
    }

    /// Пауза (по часам; UI-таймер не запрашивает перерисовки).
    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.clock.is_paused())
    }

    /// Конец видео-потока (для авто-переключения плейлиста).
    #[allow(dead_code)]
    pub fn is_ended(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|s| s.ended.load(Ordering::Relaxed))
    }

    /// Информация о видео (для UI).
    #[allow(dead_code)]
    pub fn info(&self) -> Option<&VideoInfo> {
        self.source.as_ref().map(|s| &s.info)
    }

    /// Фактический пиксельный формат показанного кадра (панель «ⓘ»):
    /// после переноса hw-кадров это NV12/P010, а не «vaapi» из codecpar.
    /// Очищается при смене источника.
    pub fn shown_pix_fmt(&self) -> Option<&str> {
        self.shown_pix_fmt.as_deref()
    }

    /// Уведомление о seek: сброс локальных `Instant`-часов и монотонности
    /// показа (позиция после seek может быть ниже прежней).
    pub fn on_seek(&mut self) {
        self.wall_last = None;
        self.last_shown_pts = None;
    }

    /// Очистить пасс (смена файла / остановка). Источник тоже отсоединяется
    /// (`has_video` гаснет): иначе после остановки видео `Renderer` вечным
    /// рендерил бы последний кадр (баг «фото не появляется после видео»).
    /// Субтитровый слой тоже сбрасывается: контекст подключается заново на
    /// новой сессии.
    pub fn clear(&mut self) {
        self.source = None;
        self.queue.clear();
        self.destroy_tex();
        self.current = None;
        self.wall_last = None;
        self.dropped = 0;
        self.last_shown_pts = None;
        self.last_clock_us = None;
        self.first_displayed = false;
        self.subs = None;
        self.gate = None;
        self.user_pause = false;
        self.last_render = None;
        self.last_render_ms = 0;
        self.shown_pix_fmt = None;
    }

    /// Освободить текстуры кэша планов и атлас субтитров
    /// (teardown / пересоздание).
    pub fn destroy_tex(&mut self) {
        if let Some(gpu) = self.gpu {
            self.destroy_frame_texs(gpu);
            if let Some(subs) = &mut self.subs
                && let Some(overlays) = subs.overlays.take()
            {
                let mut atlas = overlays.atlas;
                // SAFETY: единственная обёртка атласа.
                unsafe { placebo::pl_tex_destroy(gpu, &mut atlas) };
            }
            // Пользовательские шейдеры привязаны к gpu — пересоздать при
            // новом контексте.
            for hook in self.user_hooks.drain(..) {
                // SAFETY: хук разобран pl_mpv_user_shader_parse в этом gpu.
                unsafe { placebo::pl_mpv_user_shader_destroy(&mut { hook }) };
            }
            if let Some(icc) = self.icc.take() {
                let mut icc: placebo::pl_icc_object = icc;
                // SAFETY: единственная ссылка на объект ICC.
                unsafe { placebo::pl_icc_close(&mut icc) };
            }
        }
    }

    /// Уничтожить кэш текстур планов (GL-команды упорядочены в контексте:
    /// предыдущие отрисовки, читавшие эти текстуры, уже выполнены).
    fn destroy_frame_texs(&mut self, gpu: placebo::pl_gpu) {
        for tex in self.tex_cache.drain(..) {
            let mut tex = tex;
            // SAFETY: единственная обёртка pl_tex для этой текстуры.
            unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
        }
        self.tex_key = None;
    }

    /// Продвижение часов без аудиопотока (системные `Instant`-часы).
    /// Вызывается таймером UI и рендером.
    fn advance_wall(&mut self) {
        let Some(src) = self.source.as_ref() else { return };
        if src.has_audio_stream || src.clock.is_paused() {
            return;
        }
        let now = Instant::now();
        match self.wall_last {
            Some(last) => {
                let delta_us = now.saturating_duration_since(last).as_micros() as u64;
                // rate = 1e6: add_samples_played интерпретирует delta как мкс.
                src.clock.add_samples_played(delta_us, 1_000_000);
                self.wall_last = Some(now);
            }
            None => self.wall_last = Some(now),
        }
    }

    /// Задержка до следующей перерисовки (вызывается таймером UI).
    ///
    /// - `None` — перерисовки не нужны: таймер спит (пауза, нет видео, конец);
    ///   перезапуск через `start_video_timer` (toggle-play / новое видео).
    /// - `ZERO` — рисовать немедленно: кадр «на время» или гейт старта
    ///   (первый кадр должен выйти на экран до пуска часов).
    /// - положительная — момент показа головы очереди (`next_pts - clock`):
    ///   перерисовка планируется под реальный интервал кадров, а не под
    ///   фиксированный тик.
    pub fn redraw_delay(&mut self) -> Option<Duration> {
        let src = self.source.as_ref()?;
        if self.user_pause {
            return None;
        }
        if self.gate.is_some() {
            // Гейт старта: рисуем как можно раньше — render разрешит гейт.
            return Some(Duration::ZERO);
        }
        let clock = Arc::clone(&src.clock);
        let ended = Arc::clone(&src.ended);
        if clock.is_paused() {
            return None;
        }
        self.advance_wall();
        if self.queue.is_empty() {
            // Кадров нет: если видео не закончилось — опрашиваем дальше.
            return (!ended.load(Ordering::Relaxed)).then_some(Duration::from_millis(8));
        }
        let clock_us = clock.position_us();
        let head = self.queue.front()?;
        if head.pts_us <= clock_us.saturating_add(EARLY_SLACK_US) {
            Some(Duration::ZERO)
        } else {
            // До показа головы: планирование к моменту `next_pts - clock`
            // (с нижним пределом против спина и верхним — против сна мимо
            // закончившегося видео).
            let in_us = head.pts_us.saturating_sub(clock_us + EARLY_SLACK_US);
            Some(Duration::from_micros(in_us.clamp(4_000, 50_000)))
        }
    }

    /// Рендер текущего кадра через libplacebo: pull очереди, A/V-синхронная
    /// выкладка, загрузка в GPU и `pl_render_image`. Вызывается из
    /// `BeforeRendering` (GL current). Возвращает `true`, если кадр
    /// отрисован.
    pub fn render(&mut self, ctx: &PlaceboContext, gl: &glow::Context) -> anyhow::Result<bool> {
        let t_render = Instant::now();
        // gpu/шейдеры/ICC до заёма `self.source` (update_* требуют &mut self).
        let gpu = ctx.gpu;
        if self.gpu.is_none() {
            self.gpu = Some(gpu);
        }
        self.update_user_shaders(gpu);
        self.update_icc(ctx.log());

        let Some(src) = self.source.as_ref() else {
            return Ok(false);
        };
        // Клоны хэндлов источника: заём `src` заканчивается здесь (ниже
        // требуются `&mut self` вызовы).
        let clock = Arc::clone(&src.clock);
        let frame_rx = src.frame_rx.clone();
        let cur_serial = src.serial.load(Ordering::Relaxed);

        // Телеметрия пауз рендера. Штатные паузы (VFR-кадры, тик таймера
        // 8 мс, ожидание раннего кадра) не логируются; предупреждение —
        // только о реальном отставании:
        // - часы не двинулись между отрисовками за >100 мс при играющем
        //   аудио — кольцо осушилось (демультиплексор/декодер не успевают)
        //   либо cpal-поток остановился;
        // - предыдущая отрисовка затянулась (>25 мс) — BeforeRendering
        //   вытеснял кадровые интервалы;
        // - голова очереди опоздала к часам >50 мс и всё ещё ждёт в очереди
        //   (не показана и не отброшена — пропуск кадра не зафиксирован).
        // Большой `gap` при нормальной синхронизации — естественная статичная
        // пауза VFR-видео: голова ждёт своего PTS, опоздание — 2–9 мс, это
        // не сбой (раньше `ahead_us == 0` ложно срабатывал именно здесь).
        if self.rendered > 0
            && let Some(last) = self.last_render
            && let gap = last.elapsed()
            && gap > Duration::from_millis(100)
            && !clock.is_paused()
        {
            let clock_us = clock.position_us();
            let head_pts_us = self.queue.front().map(|f| f.pts_us);
            let head_late_us = head_pts_us.map_or(0, |p| clock_us.saturating_sub(p));
            let clock_stalled = self.last_clock_us == Some(clock_us);
            let head_stuck = head_pts_us.is_some() && head_late_us > LATE_WARN_US;
            if clock_stalled || self.last_render_ms > SLOW_RENDER_MS || head_stuck {
                tracing::warn!(
                    target: "video",
                    gap_ms = gap.as_millis() as u64,
                    render_ms = self.last_render_ms,
                    queue = self.queue.len(),
                    clock_us,
                    head_pts_us = ?head_pts_us,
                    head_late_us,
                    clock_stalled,
                    "видео: сбой отрисовки (часы стоят, отрисовка затянулась или кадр не показан вовремя)"
                );
            }
        }
        self.last_clock_us = Some(clock.position_us());

        // Кадр-страж: сохранить состояние FemtoVG; на выходе восстановить.
        let guard = GlStateGuard::new(gl);
        let viewport = guard.viewport();
        let fbo = guard.current_fbo();
        let (vp_w, vp_h) = (viewport[2], viewport[3]);

        // Фоновая заливка (letterbox), как в ImagePass.
        unsafe {
            gl.clear_color(CLEAR_COLOR[0], CLEAR_COLOR[1], CLEAR_COLOR[2], CLEAR_COLOR[3]);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        if vp_w <= 0 || vp_h <= 0 {
            drop(guard);
            return Ok(false);
        }

        let mut paused = clock.is_paused();
        let clock_us = clock.position_us();

        // ---- Pull: очередь сессии -> буфер показа ----
        // Во время гейта старта pull идёт и при «паузе» часов: первый кадр
        // должен быть загружен, чтобы разрешить гейт и пустить часы.
        // Граница запаса: не выгребать кадры дальше LOOKAHEAD от часов и
        // не держать больше REORDER_CAP. Раньше pull дренировал канал
        // целиком, а переполнение вытесняло самый ранний (ближайший к
        // показу) кадр — декодер убегал на секунды вперёд, и видео
        // замирало до подхода часов (см. телеметрию ahead_us).
        if !paused || self.gate.is_some() {
            loop {
                if self.queue.len() >= REORDER_CAP {
                    break;
                }
                if let Some(back) = self.queue.back()
                    && back.pts_us >= clock_us.saturating_add(LOOKAHEAD_US)
                {
                    break;
                }
                match frame_rx.try_recv() {
                    Ok(FrameMsg::Frame(f)) => {
                        if f.serial != cur_serial {
                            // Устаревшее поколение (после seek) — дроп.
                            self.dropped += 1;
                            continue;
                        }
                        self.queue.push_back(f);
                    }
                    Ok(FrameMsg::Eof) => break,
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }

        // ---- Гейт старта: пуск часов после готовности первого кадра ----
        // Аудио-декодер и RT-колбэк стоят, пока часы на паузе: сначала кадр
        // загружается, потом часы идут с нуля — первые кадры не «опаздывают».
        if let Some(t0) = self.gate {
            let ready = self.current.as_ref().is_some_and(|c| c.frame.serial == cur_serial)
                || self.queue.front().is_some_and(|f| f.serial == cur_serial);
            let expired = t0.elapsed() >= GATE_TIMEOUT;
            if ready || expired {
                if expired && !ready {
                    tracing::warn!(
                        target: "video",
                        timeout_s = GATE_TIMEOUT.as_secs(),
                        "видео: первый кадр не готов за таймаут — часы пущены принудительно"
                    );
                }
                self.gate = None;
                // Нарочитая пауза пользователя не расталкивается.
                if !self.user_pause {
                    clock.set_paused(false);
                    tracing::debug!(target: "video", "часы пущены (гейт старта снят: первый кадр готов)");
                }
                paused = clock.is_paused();
            }
        }

        // ---- Выкладка: показываем новейший кадр, «наступивший» по часам ----
        if !paused {
            let clock_us = clock.position_us();
            // Индекс новейшего кадра с pts <= clock + slack (ранние — ждут).
            let mut due = None;
            for (i, f) in self.queue.iter().enumerate() {
                if f.pts_us <= clock_us.saturating_add(EARLY_SLACK_US) {
                    due = Some(i);
                } else {
                    break;
                }
            }
            if let Some(idx) = due {
                // Все кадры до показанного — опоздавшие: дроп (лог по
                // порогу LATE_DROP_US).
                for old in self.queue.drain(0..idx) {
                    self.dropped += 1;
                    if self.dropped.is_multiple_of(DROP_LOG_EVERY) {
                        tracing::debug!(
                            target: "video",
                            total_drops = self.dropped,
                            late_by_us = clock_us.saturating_sub(old.pts_us),
                            "видео: кадр отброшен (отставание от звука)"
                        );
                    }
                }
                // Показать голову очереди. Кадр старее уже показанного
                // (регрессия pts в очереди — «отмотка») не показывается.
                if let Some(f) = self.queue.pop_front() {
                    if self.last_shown_pts.is_some_and(|prev| f.pts_us < prev) {
                        self.dropped += 1;
                        tracing::warn!(
                            target: "video",
                            prev_pts_us = self.last_shown_pts.unwrap_or_default(),
                            pts_us = f.pts_us,
                            "видео: кадр с регрессией pts отброшен (защита от отмотки)"
                        );
                    } else {
                        match self.display(gpu, f) {
                            Ok(()) => {
                                self.last_shown_pts = self
                                    .current
                                    .as_ref()
                                    .map(|c| c.frame.pts_us);
                            }
                            Err(err) => {
                                tracing::error!(target: "video", error = %err, "загрузка кадра в GPU не удалась");
                            }
                        }
                    }
                }
            } else if let (Some(head), Some(cur)) = (self.queue.front(), self.current.as_ref()) {
                // Голова ранняя — текущий кадр остаётся на экране; если голова
                // опоздала, а следующего нет — оставить кадр (без фриза).
                let late = clock_us.saturating_sub(head.pts_us);
                if late > LATE_DROP_US && self.queue.len() >= 2 {
                    // Обработается в следующем проходе (due найдёт idx>0).
                } else if late > LATE_DROP_US {
                    tracing::trace!(
                        target: "video",
                        late_by_us = late,
                        shown_pts_us = cur.frame.pts_us,
                        "видео: кадр опоздал, но следующий ещё не готов"
                    );
                }
            }
        }

        // ---- Субтитры: события, режим, атлас ----
        self.update_subtitles(gpu, clock.position_us(), vp_w as f32, vp_h as f32)?;

        // ---- Рендер ----
        let Some(cur) = self.current.as_ref() else {
            drop(guard);
            return Ok(false);
        };

        if !self.first_displayed {
            self.first_displayed = true;
            tracing::info!(
                target: "video",
                pts_us = cur.frame.pts_us,
                "видео: первый кадр показан"
            );
        }

        // Целевой фрейм: обёртка текущего FBO (см. ImagePass).
        // SAFETY: gpu валиден, параметры корректны.
        let target_tex: placebo::pl_tex = unsafe {
            placebo::pl_opengl_wrap(
                gpu,
                &placebo::pl_opengl_wrap_params {
                    texture: 0,
                    framebuffer: fbo.max(0) as c_uint,
                    width: vp_w,
                    height: vp_h,
                    depth: 0,
                    target: 0,
                    iformat: GL_RGBA8,
                },
            )
        };
        anyhow::ensure!(
            !target_tex.is_null(),
            "pl_opengl_wrap(fbo={fbo}, {vp_w}x{vp_h}) вернул NULL"
        );

        let result = unsafe { self.draw_frame(gpu, ctx.renderer, cur, target_tex, vp_w, vp_h) };

        // Обёрнутую target-текстуру уничтожаем после каждого кадра.
        let mut t = target_tex;
        // SAFETY: единственная обёртка этой текстуры.
        unsafe { placebo::pl_tex_destroy(gpu, &mut t) };

        result?;
        self.rendered += 1;
        self.maybe_capture(gl, vp_w, vp_h);

        // ---- Телеметрия конвейера (каждый N-й кадр, уровень debug) ----
        // Интервалы BeforeRendering, отставание головы очереди от часов и
        // суммарные дропы — по ним читаются фризы/дёрганья в логах.
        if self.rendered.is_multiple_of(RENDER_LOG_EVERY) {
            let interval_us = self
                .last_render
                .map_or(0, |t| t.elapsed().as_micros() as u64);
            let clock_us = clock.position_us();
            let head_pts_us = self.queue.front().map(|f| f.pts_us);
            tracing::debug!(
                target: "video",
                rendered = self.rendered,
                dropped = self.dropped,
                queue = self.queue.len(),
                clock_us,
                head_pts_us = ?head_pts_us,
                ahead_us = head_pts_us.map_or(0, |p| p.saturating_sub(clock_us)),
                interval_us,
                "видео: телеметрия рендера"
            );
        }
        // Длительность самой отрисовки (перед render() -> здесь): >25 мс
        // значит, что BeforeRendering съедает кадровые интервалы. Значение
        // запоминается: оно объясняет паузу до следующего `render` в логе
        // «сбой отрисовки».
        let render_ms = t_render.elapsed().as_millis() as u64;
        if render_ms > SLOW_RENDER_MS {
            tracing::warn!(
                target: "video",
                render_ms,
                rendered = self.rendered,
                "видео: отрисовка затянулась"
            );
        }
        self.last_render_ms = render_ms;
        self.last_render = Some(Instant::now());

        drop(guard);
        Ok(true)
    }

    /// Загрузить кадр в GPU (планы -> `pl_tex`) с переиспользованием
    /// текстур: пересоздание только при смене формата/размера, иначе
    /// данные загружаются в существующие текстуры (`pl_upload_plane`
    /// загружает в переданный непустой `pl_tex`). Порядок GL-потока
    /// гарантирует: предыдущая отрисовка, читавшая текстуру, выполнена
    /// до новой загрузки.
    fn display(&mut self, gpu: placebo::pl_gpu, frame: VideoFrame) -> anyhow::Result<()> {
        let pixfmt_i = {
            // SAFETY: чтение поля валидного кадра.
            unsafe { (*frame.frame.as_ptr()).format }
        };
        let Some(layout) = pixfmt_from_int(pixfmt_i) else {
            anyhow::bail!("неподдержанный пиксельный формат ({pixfmt_i})");
        };
        // Фактический формат показанного кадра — для панели «ⓘ».
        self.shown_pix_fmt = {
            // SAFETY: av_get_pix_fmt_name возвращает статическую строку или null.
            let name = unsafe { av::av_get_pix_fmt_name(layout) };
            if name.is_null() {
                None
            } else {
                Some(
                    unsafe { core::ffi::CStr::from_ptr(name) }
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        };
        let Some(spec) = layout_for(layout) else {
            anyhow::bail!(
                "пиксельный формат {pixfmt_i} не поддержан (список: yuv420/422/444, nv12/21, p010, gbrp, rgb24)"
            );
        };

        // SAFETY: чтение полей валидного кадра.
        let (width, height) = unsafe {
            let f = &*frame.frame.as_ptr();
            (f.width.max(0) as u32, f.height.max(0) as u32)
        };

        // Смена геометрии: пересоздать кэш текстур.
        let key = (pixfmt_i, width, height);
        let cache_ready = self.tex_key == Some(key) && self.tex_cache.len() == spec.planes.len();
        if !cache_ready {
            self.destroy_frame_texs(gpu);
            self.tex_key = Some(key);
            self.tex_cache
                .resize_with(spec.planes.len(), core::ptr::null);
        }

        for (i, spec) in spec.planes.iter().enumerate() {
            // SAFETY: планы кадра валидны (data[i], linesize[i]).
            let (data, row_stride) = unsafe {
                let f = &*frame.frame.as_ptr();
                (f.data[i], f.linesize[i])
            };
            anyhow::ensure!(!data.is_null() && row_stride > 0, "пустой план {i} кадра");
            let pw = width >> spec.w_shift;
            let ph = height >> spec.h_shift;
            anyhow::ensure!(pw > 0 && ph > 0, "нулевые размеры плана {i}");

            let data = placebo::pl_plane_data {
                type_: placebo::pl_fmt_type_PL_FMT_UNORM,
                width: pw as c_int,
                height: ph as c_int,
                component_size: [spec.bits as c_int, 0, 0, 0],
                component_pad: [0, 0, 0, 0],
                component_map: spec.map,
                pixel_stride: spec.pixel_stride,
                row_stride: row_stride as usize,
                pixels: data as *const c_void,
                ..unsafe { zeroed() }
            };
            let mut plane = unsafe { zeroed::<placebo::pl_plane>() };
            // SAFETY: data ссылается на валидную память плана кадра; кадр
            // живёт до конца загрузки (очередь держит AVFrame); tex — наш
            // кэш (NULL при пересоздании — тогда libplacebo создаст новый).
            let ok = unsafe { placebo::pl_upload_plane(gpu, &mut plane, &mut self.tex_cache[i], &data) };
            if !ok || self.tex_cache[i].is_null() {
                // Кэш недействителен (несовместимые параметры): сбросить,
                // следующий кадр пересоздаст текстуры.
                self.destroy_frame_texs(gpu);
                anyhow::bail!("pl_upload_plane плана {i} не удался (см. лог libplacebo)");
            }
        }

        self.current = Some(Current { frame });
        Ok(())
    }

    /// Обновление субтитрового слоя: дренаж событий, синхронизация режима,
    /// рендер libass и упаковка битмапов в атлас-оверлеи.
    fn update_subtitles(
        &mut self,
        gpu: placebo::pl_gpu,
        clock_us: u64,
        vp_w: f32,
        vp_h: f32,
    ) -> anyhow::Result<()> {
        let Some(subs) = &mut self.subs else { return Ok(()) };

        // Синхронизация режима с глобальными настройками.
        subs.engine.set_mode(settings::global().sub_mode());
        let mode = subs.engine.mode();

        match mode {
            SubMode::Off => {
                subs.plain_text = None;
                self.drop_sub_overlays(gpu);
            }
            SubMode::PlainText => {
                // Рендер libass не вызывается: чистый текст — в Slint UI.
                subs.plain_text = subs.engine.plain_text(clock_us);
                self.drop_sub_overlays(gpu);
            }
            SubMode::FullAss | SubMode::SimplifiedAss => {
                subs.plain_text = None;
                while let Ok(ev) = subs.events.try_recv() {
                    subs.engine.feed_event(ev.line);
                }
                let rendered = subs.engine.render(clock_us);
                match rendered {
                    Some(bitmaps) => self.build_sub_overlays(gpu, &bitmaps, vp_w, vp_h)?,
                    None => self.drop_sub_overlays(gpu),
                }
            }
        }
        Ok(())
    }

    /// Освободить атлас-текстуру субтитров.
    fn drop_sub_overlays(&mut self, gpu: placebo::pl_gpu) {
        if let Some(subs) = &mut self.subs
            && let Some(overlays) = subs.overlays.take()
        {
            let mut atlas = overlays.atlas;
            // SAFETY: единственная обёртка атласа.
            unsafe { placebo::pl_tex_destroy(gpu, &mut atlas) };
        }
    }

    /// Упаковать битмапы libass в R8-атлас и собрать массив `pl_overlay`
    /// (по одному на битмап, координаты — в пикселях окна через масштаб
    /// dest-прямоугольника).
    fn build_sub_overlays(
        &mut self,
        gpu: placebo::pl_gpu,
        bitmaps: &[SubBitmap],
        vp_w: f32,
        vp_h: f32,
    ) -> anyhow::Result<()> {
        if bitmaps.is_empty() {
            self.drop_sub_overlays(gpu);
            return Ok(());
        }

        // ---- Геометрия атласа: полочная упаковка ----
        // Площадь с 1px запасом (защита от билинейного «протекания» соседей).
        let total: u64 = bitmaps
            .iter()
            .map(|b| u64::from(b.w + 1) * u64::from(b.h + 1))
            .sum();
        let mut atlas_w = ((total as f64).sqrt().ceil() as i32)
            .clamp(64, ATLAS_MAX)
            // +1 на зазор упаковки: битмап ширины W занимает W+1 колонку.
            .max(bitmaps.iter().map(|b| b.w as i32 + 1).max().unwrap_or(2));
        let mut atlas_h = atlas_w;
        let fit = |bitmaps: &[SubBitmap], w: i32, h: i32| -> Option<Vec<(i32, i32)>> {
            let mut positions = Vec::with_capacity(bitmaps.len());
            let (mut x, mut y, mut shelf) = (0, 0, 0);
            for b in bitmaps {
                let (bw, bh) = (b.w as i32 + 1, b.h as i32 + 1);
                if bw > w {
                    return None; // битмап шире атласа
                }
                if x + bw > w {
                    x = 0;
                    y += shelf;
                    shelf = 0;
                }
                if y + bh > h {
                    return None; // не влезло — расширяем атлас
                }
                positions.push((x, y));
                x += bw;
                shelf = shelf.max(bh);
            }
            Some(positions)
        };
        let mut positions = fit(bitmaps, atlas_w, atlas_h);
        // Расширяем: если есть битмап шире атласа — ширину, иначе высоту
        // (блюр/тени дают крупные битмапы).
        let widest = bitmaps.iter().map(|b| b.w as i32 + 1).max().unwrap_or(2);
        while positions.is_none() && (atlas_w < ATLAS_MAX || atlas_h < ATLAS_MAX) {
            if atlas_h < ATLAS_MAX && widest <= atlas_w {
                atlas_h = (atlas_h * 2).min(ATLAS_MAX);
            } else if atlas_w < ATLAS_MAX {
                atlas_w = (atlas_w * 2).min(ATLAS_MAX);
            } else if atlas_h < ATLAS_MAX {
                atlas_h = (atlas_h * 2).min(ATLAS_MAX);
            } else {
                break;
            }
            positions = fit(bitmaps, atlas_w, atlas_h);
        }
        let Some(positions) = positions else {
            tracing::warn!(target: "video", "атлас субтитров переполнен — часть битмапов пропущена");
            // Плотно прижаться к максимуму: сверх лимита не влезают только
            // самые крупные битмапы — попробовать с меньшим числом.
            return self.build_sub_overlays(gpu, &bitmaps[..bitmaps.len() / 2], vp_w, vp_h);
        };

        let Some(subs) = self.subs.as_mut() else { return Ok(()) };

        // ---- Заполнение буфера альфы ----
        let buf_len = (atlas_w as usize) * (atlas_h as usize);
        subs.atlas_buf.clear();
        subs.atlas_buf.resize(buf_len, 0);
        for (b, (x, y)) in bitmaps.iter().zip(&positions) {
            let (bw, bh, stride) = (b.w as usize, b.h as usize, b.stride as usize);
            let base = (*y as usize) * (atlas_w as usize) + (*x as usize);
            for row in 0..bh {
                let dst = base + row * (atlas_w as usize);
                let src = row * stride;
                let len = if row + 1 == bh { bw } else { stride };
                // Последняя строка может быть короче страйда.
                let len = len.min(b.data.len().saturating_sub(src));
                if len > 0 && dst + len <= buf_len {
                    subs.atlas_buf[dst..dst + len]
                        .copy_from_slice(&b.data[src..src + len]);
                }
            }
        }

        // ---- Текстура атласа (пересоздание только при смене размера) ----
        let resize_needed = subs
            .overlays
            .as_ref()
            .is_none_or(|o| o.atlas_w != atlas_w || o.atlas_h != atlas_h);
        if resize_needed {
            if let Some(old) = subs.overlays.take() {
                let mut atlas = old.atlas;
                // SAFETY: единственная обёртка атласа.
                unsafe { placebo::pl_tex_destroy(gpu, &mut atlas) };
            }
            // SAFETY: gpu валиден; формат R8 (стандартный UNORM-формат).
            let fmt = unsafe { placebo::pl_find_named_fmt(gpu, c"r8".as_ptr()) };
            anyhow::ensure!(!fmt.is_null(), "R8-формат недоступен на этом GPU");
            // SAFETY: параметры корректны; единственный владелец.
            let atlas = unsafe {
                placebo::pl_tex_create(
                    gpu,
                    &placebo::pl_tex_params {
                        w: atlas_w,
                        h: atlas_h,
                        d: 0,
                        format: fmt,
                        sampleable: true,
                        host_writable: true,
                        ..zeroed()
                    },
                )
            };
            anyhow::ensure!(
                !atlas.is_null(),
                "создание атласа субтитров ({atlas_w}x{atlas_h}) не удалось"
            );
            subs.overlays = Some(SubOverlays {
                atlas,
                parts: Vec::new(),
                overlays: Vec::new(),
                atlas_w,
                atlas_h,
            });
        }
        let overlays = subs.overlays.as_mut().expect("атлас создан выше");
        overlays.parts.clear();
        overlays.overlays.clear();
        overlays.atlas_w = atlas_w;
        overlays.atlas_h = atlas_h;

        // SAFETY: загрузка атласа в текстуру (ptr ссылается на буфер размера
        // W*H, row_pitch = W).
        let ok = unsafe {
            placebo::pl_tex_upload(
                gpu,
                &placebo::pl_tex_transfer_params {
                    tex: overlays.atlas,
                    row_pitch: atlas_w as usize,
                    ptr: subs.atlas_buf.as_mut_ptr().cast::<c_void>(),
                    ..zeroed()
                },
            )
        };
        anyhow::ensure!(ok, "pl_tex_upload атласа не удался");

        // ---- pl_overlay: по одному на битмап ----
        // Координаты — DST_FRAME (пиксели окна); масштаб от dest-прямоуголь-
        // ника видео (видео масштабируется letterbox'ом, libass рендерит в
        // координатах видео). Поворот видео (смена осей) оверлеями не
        // отслеживается — редкий случай.
        let (dx, dy, dw, dh) = match &self.source {
            Some(src) => {
                let info = &src.info;
                let sar = if info.sar > 0.0 { info.sar } else { 1.0 };
                let rot = rotation_of(info.rotation_deg);
                dest_rect(info.width, info.height, sar, rot, vp_w, vp_h)
            }
            None => (0.0, 0.0, 0.0, 0.0),
        };
        let (video_w, video_h) = self
            .source
            .as_ref()
            .map_or((0.0, 0.0), |s| (s.info.width as f32, s.info.height as f32));
        let sx = if video_w > 0.0 { dw / video_w } else { 1.0 };
        let sy = if video_h > 0.0 { dh / video_h } else { 1.0 };

        for (b, (x, y)) in bitmaps.iter().zip(&positions) {
            if b.w == 0 || b.h == 0 {
                continue;
            }
            let [r, g, bl, a] = crate::media::subtitles::ass_color_to_rgba(b.color);
            // src — фрагмент атласа; dst — позиция битмапа в кадре (b.x/b.y
            // от libass), масштабированная dest-прямоугольником видео.
            overlays.parts.push(placebo::pl_overlay_part {
                src: placebo::pl_rect2df {
                    x0: *x as f32,
                    y0: *y as f32,
                    x1: (*x + b.w as i32) as f32,
                    y1: (*y + b.h as i32) as f32,
                },
                dst: placebo::pl_rect2df {
                    x0: dx + (b.x as f32) * sx,
                    y0: dy + (b.y as f32) * sy,
                    x1: dx + ((b.x + b.w as i32) as f32) * sx,
                    y1: dy + ((b.y + b.h as i32) as f32) * sy,
                },
                color: [r, g, bl, a],
            });
        }
        // Оверлеи собираются после заполнения parts: указатели на элементы
        // parts должны быть стабильны на время pl_render_image.
        for part in &overlays.parts {
            overlays.overlays.push(placebo::pl_overlay {
                tex: overlays.atlas,
                mode: placebo::pl_overlay_mode_PL_OVERLAY_MONOCHROME,
                coords: placebo::pl_overlay_coords_PL_OVERLAY_COORDS_DST_FRAME,
                repr: placebo::pl_color_repr {
                    sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                    levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                    // ВАЖНО: именно INDEPENDENT (straight). Цвета из libass —
                    // прямые RGBA; в renderer.c mono-путь при INDEPENDENT
                    // делает color.a *= tex.r и блендит SRC_ALPHA, при
                    // PREMULTIPLIED — color.rgba *= tex.r и blend ONE (наш
                    // не-premultiplied цвет дал бы тёмные ореолы).
                    alpha: placebo::pl_alpha_mode_PL_ALPHA_INDEPENDENT,
                    ..unsafe { zeroed() }
                },
                color: placebo::pl_color_space {
                    primaries: placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
                    transfer: placebo::pl_color_transfer_PL_COLOR_TRC_SRGB,
                    ..unsafe { zeroed() }
                },
                parts: part,
                num_parts: 1,
            });
        }
        Ok(())
    }

    /// Отрисовка текущего кадра: сборка `pl_frame` (планы, колорметрия, HDR,
    /// поворот), расчёт dest-прямоугольника (SAR + поворот) и `pl_render_image`.
    ///
    /// # Safety
    /// GL-контекст current, `gpu`/`renderer` валидны, текстуры кадра загружены.
    unsafe fn draw_frame(
        &self,
        _gpu: placebo::pl_gpu,
        renderer: placebo::pl_renderer,
        cur: &Current,
        target_tex: placebo::pl_tex,
        vp_w: i32,
        vp_h: i32,
    ) -> anyhow::Result<()> {
        // SAFETY: кадр валиден (жив в `self.current`).
        let f = unsafe { &*cur.frame.frame.as_ptr() };
        let pixfmt_i = f.format;
        let pixfmt = pixfmt_from_int(pixfmt_i)
            .ok_or_else(|| anyhow::anyhow!("неверный пиксельный формат {pixfmt_i}"))?;
        let spec = layout_for(pixfmt)
            .ok_or_else(|| anyhow::anyhow!("формат {pixfmt_i} не поддержан"))?;

        let (width, height) = (f.width.max(0) as u32, f.height.max(0) as u32);
        let is_yuv = !matches!(
            pixfmt,
            av::AVPixelFormat::AV_PIX_FMT_GBRP
                | av::AVPixelFormat::AV_PIX_FMT_GBRP10LE
                | av::AVPixelFormat::AV_PIX_FMT_GBRP16LE
                | av::AVPixelFormat::AV_PIX_FMT_RGB24
                | av::AVPixelFormat::AV_PIX_FMT_BGR24
                | av::AVPixelFormat::AV_PIX_FMT_GRAY8
                | av::AVPixelFormat::AV_PIX_FMT_GRAY16LE
        );

        // ---- pl_frame источника: планы (текстуры из кэша VideoPass) ----
        anyhow::ensure!(
            self.tex_cache.len() >= spec.planes.len()
                && self.tex_cache[..spec.planes.len()].iter().all(|t| !t.is_null()),
            "текстуры планов не загружены (display не выполнен)"
        );
        let mut planes: [placebo::pl_plane; 4] = unsafe { zeroed() };
        for (i, spec) in spec.planes.iter().enumerate() {
            planes[i] = placebo::pl_plane {
                texture: self.tex_cache[i],
                flipped: false,
                components: spec.components as c_int,
                component_mapping: spec.map,
                address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                // Хрома-планы: сдвиг сэмплирования в 0.5 пикселя.
                shift_x: if spec.w_shift > 0 { 0.5 } else { 0.0 },
                shift_y: if spec.h_shift > 0 { 0.5 } else { 0.0 },
            };
        }

        // ---- Колорметрия + HDR ----
        let mut hdr: placebo::pl_hdr_metadata = unsafe { zeroed() };
        // SAFETY: кадр валиден.
        unsafe { map_hdr_metadata(cur.frame.frame.as_ptr(), &mut hdr) };

        let image = placebo::pl_frame {
            num_planes: spec.planes.len() as c_int,
            planes,
            repr: placebo::pl_color_repr {
                sys: color_system(f.colorspace, is_yuv),
                levels: if f.color_range == av::AVColorRange::AVCOL_RANGE_JPEG {
                    placebo::pl_color_levels_PL_COLOR_LEVELS_FULL
                } else {
                    placebo::pl_color_levels_PL_COLOR_LEVELS_LIMITED
                },
                alpha: placebo::pl_alpha_mode_PL_ALPHA_UNKNOWN,
                ..unsafe { zeroed() }
            },
            color: placebo::pl_color_space {
                primaries: color_primaries(f.color_primaries),
                transfer: color_transfer(f.color_trc),
                hdr,
            },
            crop: placebo::pl_rect2df {
                x0: 0.0,
                y0: 0.0,
                x1: width as f32,
                y1: height as f32,
            },
            rotation: rotation_of(self.source.as_ref().map_or(0.0, |s| s.info.rotation_deg)),
            ..unsafe { zeroed() }
        };

        // ---- Целевой фрейм: SDR-дисплей (sRGB), dest-прямоугольник ----
        let (dx, dy, dw, dh) = dest_rect(
            width,
            height,
            self.source.as_ref().map_or(1.0, |s| if s.info.sar > 0.0 { s.info.sar } else { 1.0 }),
            rotation_of(self.source.as_ref().map_or(0.0, |s| s.info.rotation_deg)),
            vp_w as f32,
            vp_h as f32,
        );

        let target = placebo::pl_frame {
            num_planes: 1,
            planes: [
                placebo::pl_plane {
                    texture: target_tex,
                    // GL-фреймбуфер: origin снизу-слева => цель «перевёрнута».
                    flipped: true,
                    components: 4,
                    component_mapping: [0, 1, 2, 3],
                    address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                    shift_x: 0.0,
                    shift_y: 0.0,
                },
                unsafe { zeroed() },
                unsafe { zeroed() },
                unsafe { zeroed() },
            ],
            repr: placebo::pl_color_repr {
                sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                alpha: placebo::pl_alpha_mode_PL_ALPHA_PREMULTIPLIED,
                ..unsafe { zeroed() }
            },
            color: placebo::pl_color_space {
                primaries: placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
                transfer: placebo::pl_color_transfer_PL_COLOR_TRC_SRGB,
                // HDR-метаданные цели пустые: libplacebo тон-мапит HDR ->
                // SDR автоматически по разнице source/target.
                hdr: unsafe { zeroed() },
            },
            // ICC-профиль монитора (если загружен в настройках).
            icc: self.icc.unwrap_or_else(core::ptr::null),
            crop: placebo::pl_rect2df {
                x0: dx,
                y0: dy,
                x1: dx + dw,
                y1: dy + dh,
            },
            rotation: placebo::PL_ROTATION_0 as i32,
            // Субтитровый слой libass (может быть пуст — Off/PlainText).
            overlays: self
                .subs
                .as_ref()
                .and_then(|s| s.overlays.as_ref())
                .map_or(core::ptr::null(), |o| o.overlays.as_ptr()),
            num_overlays: self
                .subs
                .as_ref()
                .and_then(|s| s.overlays.as_ref())
                .map_or(0, |o| o.overlays.len() as c_int),
            ..unsafe { zeroed() }
        };

        // ---- Параметры рендера: пресет качества + тумблеры ----
        let mut params: placebo::pl_render_params = match settings::global().quality() {
            Quality::Fast => unsafe { core::ptr::read(std::ptr::addr_of!(pl_render_fast_params)) },
            Quality::Default => {
                unsafe { core::ptr::read(std::ptr::addr_of!(pl_render_default_params)) }
            }
            Quality::High => unsafe {
                core::ptr::read(std::ptr::addr_of!(pl_render_high_quality_params))
            },
        };
        if !settings::global().deband() {
            params.deband_params = core::ptr::null_mut();
        }
        if !settings::global().dither() {
            params.dither_params = core::ptr::null_mut();
        }
        // Пользовательские шейдеры (.glsl/.hook через pl_mpv_user_shader_parse).
        if !self.user_hooks.is_empty() {
            params.hooks = self.user_hooks.as_ptr();
            params.num_hooks = self.user_hooks.len() as c_int;
        }

        // Основной кадр с оверлеями субтитров (target.overlays): libplacebo
        // рисует их поверх выкладки в том же проходе. Отдельный вызов с
        // image=NULL не подходит — он очищает target перед рисованием
        // (clear_target в draw_empty_overlays).
        // Проверяем возвращаемый bool! Подробности ошибки напишет libplacebo
        // через C-колбэк pl_log_params -> tracing.
        let ok = unsafe { placebo::pl_render_image(renderer, &image, &target, &params) };
        anyhow::ensure!(ok, "pl_render_image вернул false (см. лог libplacebo выше)");
        Ok(())
    }

    /// Разобрать пользовательские шейдеры (только при доступном gpu; тексты
    /// уже прочитаны рабочим потоком). Вызывается из `render`.
    fn update_user_shaders(&mut self, gpu: placebo::pl_gpu) {
        let sources = settings::global().take_dirty_shaders();
        if sources.is_empty() {
            return;
        }
        // Новая порция источников: переразобрать весь список (старые хуки
        // освобождаем — они созданы в этом gpu).
        for hook in self.user_hooks.drain(..) {
            // SAFETY: хук разобран pl_mpv_user_shader_parse в этом gpu.
            unsafe { placebo::pl_mpv_user_shader_destroy(&mut { hook }) };
        }
        for src in sources {
            // SAFETY: gpu валиден; src.data живёт на время вызова
            // (libplacebo копирует разобранное в структуру хука).
            let hook = unsafe {
                placebo::pl_mpv_user_shader_parse(
                    gpu,
                    src.data.as_ptr().cast::<c_char>(),
                    src.data.len(),
                )
            };
            if hook.is_null() {
                tracing::warn!(target: "video", shader = %src.name, "шейдер не разобран libplacebo");
            } else {
                tracing::info!(target: "video", shader = %src.name, "шейдер подключён");
                self.user_hooks.push(hook);
            }
        }
    }

    /// Разобрать (или снять) ICC-профиль монитора. Требует `pl_log` контекста.
    fn update_icc(&mut self, log: placebo::pl_log) {
        let Some(update) = settings::global().take_dirty_icc() else { return };
        if let Some(old) = self.icc.take() {
            let mut old: placebo::pl_icc_object = old;
            // SAFETY: единственная ссылка на объект ICC.
            unsafe { placebo::pl_icc_close(&mut old) };
        }
        let Some((path, bytes)) = update else { return };
        // SAFETY: log валиден; bytes живёт на время вызова (объект держит
        // свою копию профиля), hash — произвольная сигнатура кеша.
        let obj = unsafe {
            placebo::pl_icc_open(
                log,
                &placebo::pl_icc_profile {
                    data: bytes.as_ptr().cast::<c_void>(),
                    len: bytes.len(),
                    signature: {
                        // FNV-1a: стабильная сигнатура содержимого профиля.
                        let mut h: u64 = 0xcbf29ce484222325;
                        for &b in &bytes {
                            h ^= u64::from(b);
                            h = h.wrapping_mul(0x100000001b3);
                        }
                        h
                    },
                },
                core::ptr::null(),
            )
        };
        if obj.is_null() {
            tracing::warn!(target: "video", path = %path.display(), "ICC-профиль не открыт");
        } else {
            tracing::info!(target: "video", path = %path.display(), "ICC-профиль применён");
            self.icc = Some(obj);
        }
    }
}

impl Default for VideoPass {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VideoPass {
    fn drop(&mut self) {
        self.destroy_tex();
    }
}

/// Aspect-fit прямоугольник видео в окне с учётом SAR и поворота
/// (физические пиксели, y вниз).
fn dest_rect(w: u32, h: u32, sar: f32, rotation: c_int, win_w: f32, win_h: f32) -> (f32, f32, f32, f32) {
    // Поворот на 90/270 меняет местами размеры отображения.
    let rotated = rotation == placebo::PL_ROTATION_90 as i32
        || rotation == placebo::PL_ROTATION_270 as i32;
    let (dw_px, dh_px) = if rotated {
        (h as f32, w as f32)
    } else {
        (w as f32, h as f32)
    };
    // SAR: пиксель растянут по ширине (DAR = W*sar / H).
    let aw = dw_px * sar;
    let ah = dh_px;
    let scale = if aw > 0.0 && ah > 0.0 {
        (win_w / aw).min(win_h / ah)
    } else {
        1.0
    };
    let dw = aw * scale;
    let dh = ah * scale;
    ((win_w - dw) / 2.0, (win_h - dh) / 2.0, dw, dh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dest_rect_aspect_fit_centered() {
        // 1920x1080 в 1280x720: точный fit по ширине и высоте.
        let (dx, dy, dw, dh) = dest_rect(1920, 1080, 1.0, placebo::PL_ROTATION_0 as i32, 1280.0, 720.0);
        assert_eq!((dx, dy), (0.0, 0.0));
        assert_eq!((dw, dh), (1280.0, 720.0));

        // 640x360 (16:9) в квадратном окне: letterbox сверху/снизу.
        let (dx, dy, dw, dh) = dest_rect(640, 360, 1.0, placebo::PL_ROTATION_0 as i32, 720.0, 720.0);
        assert_eq!(dx, 0.0);
        assert!((dy - 157.5).abs() < 0.01, "dy={dy}");
        assert!((dw - 720.0).abs() < 0.01, "dw={dw}");
        assert!((dh - 405.0).abs() < 0.01, "dh={dh}");

        // SAR 2.0: удвоенная ширина отображения.
        let (dx, _dy, dw, dh) = dest_rect(100, 100, 2.0, placebo::PL_ROTATION_0 as i32, 400.0, 100.0);
        assert!((dw - 200.0).abs() < 0.01, "dw={dw}");
        assert!((dx - 100.0).abs() < 0.01);
        assert!((dh - 100.0).abs() < 0.01);

        // Поворот 90: 1920x1080 отображается как 1080x1920, fit в окно
        // 1000x2000 по ширине: scale = 1000/1080, dh = 1920*1000/1080.
        let (_dx, _dy, dw, dh) = dest_rect(1920, 1080, 1.0, placebo::PL_ROTATION_90 as i32, 1000.0, 2000.0);
        assert!((dw - 1000.0).abs() < 0.01, "dw={dw}");
        assert!((dh - 1777.78).abs() < 0.5, "dh={dh}");
    }

    #[test]
    fn rotation_maps_degrees_to_quarter_turns() {
        assert_eq!(rotation_of(0.0), placebo::PL_ROTATION_0 as i32);
        assert_eq!(rotation_of(-90.0), placebo::PL_ROTATION_270 as i32);
        assert_eq!(rotation_of(90.0), placebo::PL_ROTATION_90 as i32);
        assert_eq!(rotation_of(180.0), placebo::PL_ROTATION_180 as i32);
        assert_eq!(rotation_of(270.0), placebo::PL_ROTATION_270 as i32);
        assert_eq!(rotation_of(360.0), placebo::PL_ROTATION_0 as i32);
    }

    #[test]
    fn layout_covers_h264_hevc_av1_formats() {
        // Форматы типичных H.264/HEVC/AV1-видео должны быть поддержаны.
        let required = [
            av::AVPixelFormat::AV_PIX_FMT_YUV420P,
            av::AVPixelFormat::AV_PIX_FMT_YUVJ420P,
            av::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
            av::AVPixelFormat::AV_PIX_FMT_YUV444P,
            av::AVPixelFormat::AV_PIX_FMT_NV12,
            av::AVPixelFormat::AV_PIX_FMT_P010LE,
            av::AVPixelFormat::AV_PIX_FMT_GBRP,
            av::AVPixelFormat::AV_PIX_FMT_RGB24,
        ];
        for p in required {
            assert!(layout_for(p).is_some(), "формат {p:?} не поддержан");
        }
        // Раскладка YUV420P: 3 плана, хрома — полразмера.
        let l = layout_for(av::AVPixelFormat::AV_PIX_FMT_YUV420P).unwrap();
        assert_eq!(l.planes.len(), 3);
        assert_eq!((l.planes[1].w_shift, l.planes[1].h_shift), (1, 1));
        assert_eq!(l.planes[1].map[0], 1, "план 1 — Cb (канал 1)");
        assert_eq!(l.planes[2].map[0], 2, "план 2 — Cr (канал 2)");
        // NV12: 2 плана, второй — interleaved CbCr.
        let l = layout_for(av::AVPixelFormat::AV_PIX_FMT_NV12).unwrap();
        assert_eq!(l.planes.len(), 2);
        assert_eq!(l.planes[1].components, 2);
        assert_eq!(l.planes[1].pixel_stride, 2);
    }
}
