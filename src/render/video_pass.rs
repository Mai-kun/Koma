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

use core::ffi::{c_int, c_uint, c_void};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::{Receiver, TryRecvError};
use ffmpeg_sys_next as av;
use glow::HasContext;

use super::context::{CLEAR_COLOR, PlaceboContext};
use super::gl_state::GlStateGuard;
use super::placebo;
use crate::audio::clock::AudioClock;
use crate::media::video_dec::{FrameMsg, VideoFrame, VideoInfo};

/// `GL_RGBA8` — внутренний формат target-обёртки (см. `pl_opengl_wrap_params`).
const GL_RGBA8: c_int = 0x8058;

/// Допуск раннего показа: кадр с PTS до clock+SLACK считается «на время».
const EARLY_SLACK_US: u64 = 1_000;
/// Опоздание, при котором кадр отбрасывается при наличии следующего.
const LATE_DROP_US: u64 = 20_000;
/// Период лога пропущенных кадров (сумма) — чтобы не заваливать журнал.
const DROP_LOG_EVERY: u64 = 30;
/// Лимит буфера переупорядочивания на UI-стороне (страховка от потока кадров).
const REORDER_CAP: usize = 12;

/// `pl_render_default_params` — C-глобал libplacebo (deband/dither/tone-map
/// дефолты). В биндинги bindgen не попал (allowlist `PL_.*` — верхний регистр),
/// объявляем вручную; символ проверен в libplacebo.so.
unsafe extern "C" {
    static pl_render_default_params: placebo::pl_render_params;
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

/// Загруженные текстуры текущего кадра.
struct Current {
    frame: VideoFrame,
    textures: Vec<placebo::pl_tex>,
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
fn pixfmt_from_int(v: i32) -> Option<av::AVPixelFormat> {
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
    /// Локальные `Instant`-часы для видео без аудиопотока.
    wall_last: Option<Instant>,
    /// Суммарно отброшено кадров (поздних/устаревших) — для лога.
    dropped: u64,
    /// Логирован ли уже первый показ (диагностика запуска).
    first_displayed: bool,
}

impl VideoPass {
    pub fn new() -> Self {
        Self {
            source: None,
            queue: VecDeque::new(),
            current: None,
            gpu: None,
            wall_last: None,
            dropped: 0,
            first_displayed: false,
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
    }

    /// Есть ли активное видео (UI: курсор, таймеры).
    pub fn has_video(&self) -> bool {
        self.source.is_some()
    }

    /// Пауза (по часам; UI-таймер не запрашивает перерисовки).
    pub fn is_paused(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.clock.is_paused())
    }

    /// Конец видео-потока (для авто-переключения плейлиста).
    pub fn is_ended(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|s| s.ended.load(Ordering::Relaxed))
    }

    /// Информация о видео (для UI).
    pub fn info(&self) -> Option<&VideoInfo> {
        self.source.as_ref().map(|s| &s.info)
    }

    /// Уведомление о seek: сброс локальных `Instant`-часов.
    pub fn on_seek(&mut self) {
        self.wall_last = None;
    }

    /// Очистить пасс (смена файла / остановка).
    pub fn clear(&mut self) {
        self.queue.clear();
        self.destroy_tex();
        self.current = None;
        self.wall_last = None;
        self.dropped = 0;
        self.first_displayed = false;
    }

    /// Освободить текстуры текущего кадра (teardown / пересоздание).
    pub fn destroy_tex(&mut self) {
        if let Some(mut cur) = self.current.take()
            && let Some(gpu) = self.gpu
        {
            for tex in cur.textures.drain(..) {
                let mut tex = tex;
                // SAFETY: единственная обёртка pl_tex для этой текстуры.
                unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
            }
        }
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

    /// Нужна ли перерисовка прямо сейчас (вызывается таймером UI ~8 мс).
    /// Ранний кадр -> false (текущий остаётся на экране); кадр «на время»
    /// или пустая очередь -> true.
    pub fn needs_redraw(&mut self) -> bool {
        let Some(src) = self.source.as_ref() else { return false };
        let clock = Arc::clone(&src.clock);
        let ended = Arc::clone(&src.ended);
        if clock.is_paused() {
            return false;
        }
        self.advance_wall();
        if self.queue.is_empty() {
            // Кадров нет: если видео не закончилось — опрашиваем дальше.
            return !ended.load(Ordering::Relaxed);
        }
        let clock_us = clock.position_us();
        match self.queue.front() {
            Some(f) => f.pts_us <= clock_us.saturating_add(EARLY_SLACK_US),
            None => true,
        }
    }

    /// Рендер текущего кадра через libplacebo: pull очереди, A/V-синхронная
    /// выкладка, загрузка в GPU и `pl_render_image`. Вызывается из
    /// `BeforeRendering` (GL current). Возвращает `true`, если кадр
    /// отрисован.
    pub fn render(&mut self, ctx: &PlaceboContext, gl: &glow::Context) -> anyhow::Result<bool> {
        let Some(src) = self.source.as_ref() else {
            return Ok(false);
        };
        let gpu = ctx.gpu;
        if self.gpu.is_none() {
            self.gpu = Some(gpu);
        }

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

        let paused = src.clock.is_paused();

        // ---- Pull: очередь сессии -> буфер переупорядочивания ----
        if !paused {
            let cur_serial = src.serial.load(Ordering::Relaxed);
            loop {
                match src.frame_rx.try_recv() {
                    Ok(FrameMsg::Frame(mut f)) => {
                        if f.serial != cur_serial {
                            // Устаревшее поколение (после seek) — дроп.
                            self.dropped += 1;
                            continue;
                        }
                        if self.queue.len() >= REORDER_CAP {
                            self.queue.pop_front();
                            self.dropped += 1;
                        }
                        self.queue.push_back(f);
                    }
                    Ok(FrameMsg::Eof) => break,
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }

        // ---- Выкладка: показываем новейший кадр, «наступивший» по часам ----
        if !paused {
            let clock_us = src.clock.position_us();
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
                    if self.dropped % DROP_LOG_EVERY == 0 {
                        tracing::debug!(
                            target: "video",
                            total_drops = self.dropped,
                            late_by_us = clock_us.saturating_sub(old.pts_us),
                            "видео: кадр отброшен (отставание от звука)"
                        );
                    }
                }
                // Показать голову очереди.
                if let Some(f) = self.queue.pop_front() {
                    match self.display(gpu, f) {
                        Ok(()) => {}
                        Err(err) => {
                            tracing::error!(target: "video", error = %err, "загрузка кадра в GPU не удалась");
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
        let mut target_tex: placebo::pl_tex = unsafe {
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

        drop(guard);
        result?;

        Ok(true)
    }

    /// Загрузить кадр в GPU (планы -> `pl_tex`). Старые текстуры уничтожаются
    /// после успешной загрузки новых.
    fn display(&mut self, gpu: placebo::pl_gpu, frame: VideoFrame) -> anyhow::Result<()> {
        let pixfmt_i = {
            // SAFETY: чтение поля валидного кадра.
            unsafe { (*frame.frame.as_ptr()).format }
        };
        let Some(layout) = pixfmt_from_int(pixfmt_i) else {
            anyhow::bail!("неподдержанный пиксельный формат ({pixfmt_i})");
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

        let mut textures = Vec::with_capacity(spec.planes.len());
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
            let mut tex: placebo::pl_tex = core::ptr::null_mut();
            let mut plane = unsafe { zeroed::<placebo::pl_plane>() };
            // SAFETY: data ссылается на валидную память плана кадра; кадр
            // живёт до конца рендера (очередь держит AVFrame).
            let ok = unsafe { placebo::pl_upload_plane(gpu, &mut plane, &mut tex, &data) };
            if !ok || tex.is_null() {
                // Уничтожить уже загруженные планы.
                for t in textures.drain(..) {
                    let mut t = t;
                    // SAFETY: единственная обёртка.
                    unsafe { placebo::pl_tex_destroy(gpu, &mut t) };
                }
                anyhow::bail!("pl_upload_plane плана {i} не удался (см. лог libplacebo)");
            }
            textures.push(tex);
        }

        // Новые текстуры готовы — старые больше не нужны.
        self.destroy_tex();
        self.current = Some(Current { frame, textures });
        Ok(())
    }

    /// Отрисовка текущего кадра: сборка `pl_frame` (планы, колорметрия, HDR,
    /// поворот), расчёт dest-прямоугольника (SAR + поворот) и `pl_render_image`.
    ///
    /// # Safety
    /// GL-контекст current, `gpu`/`renderer` валидны, текстуры кадра загружены.
    unsafe fn draw_frame(
        &self,
        gpu: placebo::pl_gpu,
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

        // ---- pl_frame источника: планы ----
        let mut planes: [placebo::pl_plane; 4] = unsafe { zeroed() };
        for (i, spec) in spec.planes.iter().enumerate() {
            planes[i] = placebo::pl_plane {
                texture: cur.textures[i],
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
            crop: placebo::pl_rect2df {
                x0: dx,
                y0: dy,
                x1: dx + dw,
                y1: dy + dh,
            },
            rotation: placebo::PL_ROTATION_0 as i32,
            ..unsafe { zeroed() }
        };

        // Дефолтные параметры рендера: YUV->RGB, HDR tone mapping (SDR-цель),
        // дебандинг и дизеринг включены дефолтами libplacebo.
        let params: &placebo::pl_render_params = unsafe { &*core::ptr::addr_of!(pl_render_default_params) };

        // Проверяем возвращаемый bool! Подробности ошибки напишет libplacebo
        // через C-колбэк pl_log_params -> tracing.
        let ok = unsafe { placebo::pl_render_image(renderer, &image, &target, params) };
        anyhow::ensure!(ok, "pl_render_image вернул false (см. лог libplacebo выше)");
        Ok(())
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
