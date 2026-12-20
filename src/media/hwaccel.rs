//! Аппаратное ускорение декодирования.
//!
//! Единственный модуль, где разрешены платформенные
//! `#[cfg(target_os = ...)]` для логики декодирования (AGENT.md, инвариант 4).
//!
//! Windows: `AV_HWDEVICE_TYPE_D3D11VA`, Linux: `AV_HWDEVICE_TYPE_VAAPI`.
//! Настройка декодера: `get_format`-коллбэк выбирает аппаратный формат из
//! предложенных (`avcodec_get_hw_config` по предпочтительному типу устройства),
//! `hw_device_ctx` держит ссылку на созданное устройство. Если устройство или
//! конфигурация кодека недоступны — [`attach`] возвращает `false`, декодер
//! открывается как программный (бесшовный откат при открытии).
//!
//! Рендер (`pl_opengl`) не умеет импортировать VA/D3D11-поверхности напрямую
//! (libplacebo собран без libav-поддержки), поэтому кадры из аппаратного
//! декодера переносятся `av_hwframe_transfer_data` в системную память
//! (NV12/P010) через [`HwFramePool`] — пул переиспользуемых `AVFrame`-буферов.
//! Слот пула возвращается в пул в момент, когда потребитель (рендер) сбрасывает
//! свою ссылку: [`PoolSlot`] — поле [`crate::media::video_dec::VideoFrame`],
//! `Drop` которого уведомляет пул по каналу. Рециркуляция без копий и без
//! гонок: к моменту возврата слота ссылка потребителя уже отпущена.
//!
//! Если аппаратный декодер даёт сбой на конкретном кодеке/профиле во время
//! воспроизведения (ошибка переноса, устойчивые ошибки декодирования),
//! видео-конвейер переоткрывает декодер из копии параметров потока уже без
//! hw-acceleration — см. [`crate::media::video_dec::video_thread`].

use core::ffi::c_int;
use std::sync::mpsc::{Receiver, Sender, channel};

use ffmpeg_sys_next as av;

use crate::media::ffmpeg_lazy::{AvError, ffi};

/// Предпочтительный аппаратный бэкенд платформы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // платформенные варианты конструируются условно
pub enum HwaccelBackend {
    /// Video Acceleration API (Linux).
    VaApi,
    /// Direct3D 11 Video Acceleration (Windows).
    D3d11Va,
    /// Программное декодирование.
    None,
}

pub fn detect_backend() -> HwaccelBackend {
    #[cfg(target_os = "linux")]
    {
        HwaccelBackend::VaApi
    }
    #[cfg(target_os = "windows")]
    {
        HwaccelBackend::D3d11Va
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        HwaccelBackend::None
    }
}

/// Предпочтительный тип `AVHWDeviceType` для этой платформы.
pub fn preferred_device_type() -> av::AVHWDeviceType {
    match detect_backend() {
        HwaccelBackend::VaApi => av::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        HwaccelBackend::D3d11Va => av::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
        HwaccelBackend::None => av::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE,
    }
}

/// Вариант единственного файла с платформенными cfg: имя бэкенда для логов.
pub fn backend_name() -> &'static str {
    match detect_backend() {
        HwaccelBackend::VaApi => "vaapi",
        HwaccelBackend::D3d11Va => "d3d11va",
        HwaccelBackend::None => "none",
    }
}

/// RAII `AVBufferRef` (`av_buffer_unref`): ссылка на hw-устройство или
/// hw-контекст кадров.
pub struct AvBufferRef {
    ptr: *mut av::AVBufferRef,
}

unsafe impl Send for AvBufferRef {}

impl AvBufferRef {
    /// Принять владение уже инкрементированной ссылкой.
    ///
    /// # Safety
    /// `ptr` — валидный `*mut AVBufferRef`, владение передаётся.
    pub unsafe fn from_raw(ptr: *mut av::AVBufferRef) -> Self {
        Self { ptr }
    }
}

impl Drop for AvBufferRef {
    fn drop(&mut self) {
        // SAFETY: единственный владелец этой ссылки.
        unsafe { av::av_buffer_unref(&mut self.ptr) };
    }
}

/// Результат успешной настройки аппаратного декодера: пиксельный формат,
/// который декодер выберет через `get_format`, и ссылка на устройство
/// (`hw_device_ctx` контекста держит свою инкрементированную копию).
pub struct HwSetup {
    #[allow(dead_code)] // диагностика; формат кадров проверяется is_hw_format
    pub pix_fmt: av::AVPixelFormat,
    /// Держится до конца жизни HwSetup для порядка уничтожения
    /// (контекст декодера умирает раньше устройства).
    #[allow(dead_code)]
    device: AvBufferRef,
}

/// Подобрать конфигурацию декодера для предпочтительного типа устройства
/// (`avcodec_get_hw_config`, метод `AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX`).
fn find_hw_config(codec: *const av::AVCodec) -> Option<*const av::AVCodecHWConfig> {
    let preferred = preferred_device_type();
    for index in 0.. {
        // SAFETY: codec — валидный AVCodec, index — последовательный перебор.
        let config = unsafe { av::avcodec_get_hw_config(codec, index) };
        if config.is_null() {
            return None;
        }
        // SAFETY: config валиден (ненулевой возврат avcodec_get_hw_config).
        let c = unsafe { &*config };
        if c.device_type == preferred
            && (c.methods & (av::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int)) != 0
        {
            return Some(config);
        }
    }
    None
}

/// `get_format`-коллбэк: выбрать аппаратный формат, если он предложен
/// декодером; иначе первый программный (декодер продолжит без hw).
///
/// Конфигурации берутся прямо из `codec` (`avcodec_get_hw_config`) — коллбэк
/// не несёт внешнего состояния, поэтому безопасен как глобальный C-функционал.
unsafe extern "C" fn hw_get_format(
    ctx: *mut av::AVCodecContext,
    formats: *const av::AVPixelFormat,
) -> av::AVPixelFormat {
    // SAFETY: контекст декодера валиден (вызван libavcodec из open2/receive).
    let codec = unsafe { (*ctx).codec };
    let Some(config) = find_hw_config(codec) else {
        return fallback_format(formats);
    };
    // SAFETY: config валиден.
    let hw_fmt = unsafe { (*config).pix_fmt };
    let mut i = 0usize;
    loop {
        // SAFETY: чтение элемента массива форматов (завершается AV_PIX_FMT_NONE).
        let fmt = unsafe { *formats.add(i) };
        if fmt == av::AVPixelFormat::AV_PIX_FMT_NONE {
            break;
        }
        if fmt == hw_fmt {
            return hw_fmt;
        }
        i += 1;
    }
    fallback_format(formats)
}

/// Первый предложенный программный формат (фолбэк `get_format`).
fn fallback_format(formats: *const av::AVPixelFormat) -> av::AVPixelFormat {
    // SAFETY: первый элемент массива форматов всегда валиден.
    unsafe { *formats }
}

/// Настроить аппаратное декодирование на контексте ДО `avcodec_open2`:
/// `get_format` + `hw_device_ctx`. Возвращает `false`, если конфигурация
/// недоступна (нет hw-конфига у кодека или устройство не создаётся) —
/// вызывающий бесшовно открывает программный декодер.
pub fn attach(ctx: *mut av::AVCodecContext) -> bool {
    if detect_backend() == HwaccelBackend::None {
        return false;
    }
    // SAFETY: контекст выделен avcodec_alloc_context3 (ещё не открыт).
    let codec = unsafe { (*ctx).codec };
    let Some(_config) = find_hw_config(codec) else {
        tracing::debug!(target: "video", backend = backend_name(), "hwaccel: конфигурация кодека не найдена");
        return false;
    };
    // SAFETY: config валиден.
    let mut device_ref: *mut av::AVBufferRef = core::ptr::null_mut();
    // SAFETY: device_ref — корректный out-параметр; без драйвера/пути (по
    // умолчанию), без опций.
    let code = unsafe {
        av::av_hwdevice_ctx_create(
            &mut device_ref,
            preferred_device_type(),
            core::ptr::null(),
            core::ptr::null_mut(),
            0,
        )
    };
    if code < 0 || device_ref.is_null() {
        tracing::info!(
            target: "video",
            backend = backend_name(),
            code,
            "hwaccel: устройство недоступно (откат на программный декодер)"
        );
        return false;
    }

    // Контекст держит свою ссылку (av_buffer_ref); наша — в HwSetup.
    // SAFETY: device_ref валиден.
    let ctx_ref = unsafe { av::av_buffer_ref(device_ref) };
    if ctx_ref.is_null() {
        let mut owned = device_ref;
        // SAFETY: единственный владелец.
        unsafe { av::av_buffer_unref(&mut owned) };
        return false;
    }

    // SAFETY: контекст и ссылки валидны; get_format — глобальная C-функция.
    unsafe {
        (*ctx).get_format = Some(hw_get_format);
        (*ctx).hw_device_ctx = ctx_ref;
    }
    tracing::info!(target: "video", backend = backend_name(), "hwaccel: устройство настроено");
    true
}

/// Настроенный декодер (hw): связка «контекст + устройство». Порядок
/// уничтожения: контекст (Drop у `AvCodecCtx` у владельца) -> устройство.
pub fn open_decoder(
    codecpar: *const av::AVCodecParameters,
) -> Result<(ffi::AvCodecCtx, Option<HwSetup>), AvError> {
    // Пытаемся hw: setup ставит get_format/hw_device_ctx до open2.
    let attempt = |hw: bool| {
        ffi::AvCodecCtx::open_decoder_par(
            codecpar,
            if hw {
                Some(&|ctx: *mut av::AVCodecContext| attach(ctx))
            } else {
                None
            },
        )
    };
    match attempt(true) {
        Ok(ctx) => {
            // Пиксельный формат из конфигурации (get_format выберет его же).
            // SAFETY: codec валиден внутри открытого контекста.
            let pix_fmt = unsafe {
                find_hw_config((*ctx.as_ptr()).codec)
                    .map_or(av::AVPixelFormat::AV_PIX_FMT_NONE, |c| (*c).pix_fmt)
            };
            // Устройство из контекста: забираем ссылку для связки.
            // SAFETY: поле hw_device_ctx валидно (установлено attach'ем).
            let dev_ptr = unsafe { (*ctx.as_ptr()).hw_device_ctx };
            let device = if dev_ptr.is_null() {
                None
            } else {
                // SAFETY: инкремент ссылки контекста (порядок Drop: контекст
                // умирает раньше устройства-обёртки).
                let extra = unsafe { av::av_buffer_ref(dev_ptr) };
                Some(HwSetup {
                    pix_fmt,
                    device: unsafe { AvBufferRef::from_raw(extra) },
                })
            };
            Ok((ctx, device))
        }
        Err(hw_err) => {
            tracing::info!(
                target: "video",
                error = %hw_err,
                backend = backend_name(),
                "hwaccel: открытие hw-декодера не удалось, откат на программный"
            );
            let ctx = attempt(false)?;
            Ok((ctx, None))
        }
    }
}

/// Аппаратный ли пиксельный формат (флаг `AV_PIX_FMT_FLAG_HWACCEL` в
/// дескрипторе). Список hw-форматов конечен — сверяем по значению.
pub fn is_hw_format(fmt: c_int) -> bool {
    const HW_FORMATS: [av::AVPixelFormat; 8] = [
        av::AVPixelFormat::AV_PIX_FMT_VAAPI,
        av::AVPixelFormat::AV_PIX_FMT_D3D11,
        av::AVPixelFormat::AV_PIX_FMT_CUDA,
        av::AVPixelFormat::AV_PIX_FMT_QSV,
        av::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
        av::AVPixelFormat::AV_PIX_FMT_MEDIACODEC,
        av::AVPixelFormat::AV_PIX_FMT_VDPAU,
        av::AVPixelFormat::AV_PIX_FMT_OPENCL,
    ];
    let Some(fmt) = HW_FORMATS.into_iter().find(|f| *f as c_int == fmt) else {
        return false;
    };
    // SAFETY: fmt — валидный enum-вариант пиксельного формата.
    let desc = unsafe { av::av_pix_fmt_desc_get(fmt) };
    if desc.is_null() {
        return false;
    }
    // SAFETY: desc валиден (ненулевой возврат av_pix_fmt_desc_get).
    unsafe { ((*desc).flags & (av::AV_PIX_FMT_FLAG_HWACCEL as u64)) != 0 }
}

/// Уведомление о возврате слота пула: `PoolSlot` живёт в `VideoFrame`, и его
/// `Drop` (момент, когда потребитель отбросил кадр) возвращает индекс слота.
struct PoolReturn(Sender<usize>);

impl PoolReturn {
    fn release(&self, idx: usize) {
        // Канал ограничен числом слотов; полным быть не может (каждый слот
        // возвращает не более одного билета).
        let _ = self.0.send(idx);
    }
}

/// Талон слота пула: умирает вместе с `VideoFrame` (владелец кадра на стороне
/// рендера) и возвращает слот пулу.
pub struct PoolSlot {
    idx: usize,
    owner: PoolReturn,
}

impl Drop for PoolSlot {
    fn drop(&mut self) {
        self.owner.release(self.idx);
    }
}

struct PoolEntry {
    /// Переиспользуемый кадр (ссылка на выделенный буфер NV12/P010).
    frame: Option<ffi::AvFrame>,
    busy: bool,
}

/// Пул системных кадров для `av_hwframe_transfer_data` с переиспользованием
/// буферов. Живёт в видео-потоке; возвраты слотов приходят по каналу от
/// [`PoolSlot`].
///
/// Инвариант размера: пул растёт лениво и всегда покрывает максимум
/// одновременно живых кадров — `frame_tx.capacity()` (очередь сессии) + кадр
/// в `VideoPass` (current) + буфер переупорядочивания рендера + запас
/// декодера, т.е. под нагрузкой ≥ 8–10 слотов. Ни зависаний, ни отбрасываний
/// при временной занятости нет по построению: нет свободного слота нужной
/// геометрии — выделяется новый (блокировок в `transfer` не существует,
/// ошибок нехватки не бывает — откат на софт из-за пула невозможен).
///
/// Инвариант индексов: `entries` только растёт (никакой компакции —
/// [`PoolSlot::idx`] у потребителей обязан оставаться валидным до возврата
/// слота). Свободные слоты чужой геометрии переиспользуются на месте
/// (`allocate`), поэтому «мёртвые» буферы не копятся.
pub struct HwFramePool {
    entries: Vec<PoolEntry>,
    return_tx: Sender<usize>,
    return_rx: Receiver<usize>,
}

// SAFETY: слоты передаются между потоками только через VideoFrame (AvFrame
// Send), канал — std::mpsc; сам пул остаётся в видео-потоке.
unsafe impl Send for HwFramePool {}

impl HwFramePool {
    pub fn new() -> Self {
        let (return_tx, return_rx) = channel();
        Self {
            entries: Vec::new(),
            return_tx,
            return_rx,
        }
    }

    /// Выкачать вернувшиеся слоты (кадры отброшены потребителями).
    fn collect(&mut self) {
        while let Ok(idx) = self.return_rx.try_recv() {
            if let Some(entry) = self.entries.get_mut(idx) {
                entry.busy = false;
            }
        }
    }

    /// Выделить слот нужного размера/формата (лениво, по первому требованию).
    ///
    /// Индексы стабильны: вектор только растёт. При нехватке слота — новый
    /// (никогда не ошибка); при смене геометрии один свободный слот чужой
    /// геометрии переиспользуется на месте (буфер перевыделяется), остальные
    /// ждут возврата потребителями.
    fn allocate(&mut self, width: c_int, height: c_int, fmt: c_int) -> Result<usize, AvError> {
        // Свободный слот подходящей геометрии — реиспользуем.
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if entry.busy {
                continue;
            }
            if let Some(frame) = &entry.frame {
                // SAFETY: чтение полей выделенного кадра пула.
                let f = unsafe { &*frame.as_ptr() };
                if f.width == width && f.height == height && f.format == fmt {
                    entry.busy = true;
                    return Ok(i);
                }
            }
        }
        // Нет свободного слота нужной геометрии: занятые держат кадры у
        // потребителей (ждут возврата), свободные чужой геометрии
        // перевыделяем на месте — индексы не смещаются.
        let reuse = self.entries.iter().position(|e| !e.busy);
        let idx = match reuse {
            Some(i) => i,
            None => {
                self.entries.push(PoolEntry {
                    frame: None,
                    busy: false,
                });
                self.entries.len() - 1
            }
        };
        let mut frame = ffi::AvFrame::new();
        {
            // SAFETY: свежевыделенный пустой кадр.
            let ptr = frame.as_mut_ptr();
            unsafe {
                (*ptr).format = fmt;
                (*ptr).width = width;
                (*ptr).height = height;
            }
            // SAFETY: поля кадра заполнены выше; align=32 (требование libavutil).
            let code = unsafe { av::av_frame_get_buffer(ptr, 32) };
            if code < 0 {
                return Err(AvError::new(code, "av_frame_get_buffer (hw-pool)"));
            }
        }
        self.entries[idx] = PoolEntry {
            frame: Some(frame),
            busy: true,
        };
        // Телеметрия: рост пула = потребители держат кадры дольше обычного
        // (полный кадровый буфер, большой reorder-буфер рендера).
        tracing::debug!(
            target: "video",
            slots = self.entries.len(),
            width,
            height,
            "hw-pool: выделен новый слот (ленивый рост)"
        );
        Ok(idx)
    }

    /// Перенести аппаратный кадр в системную память (NV12/P010) через слот
    /// пула. Возвращает кадр-владелец (разделяет буфер слота) и талон слота.
    pub fn transfer(
        &mut self,
        src: *const av::AVFrame,
    ) -> Result<(ffi::AvFrame, PoolSlot), AvError> {
        self.collect();

        // Формат/размер цели: sw_format контекста кадров декодера.
        // SAFETY: src — валидный аппаратный кадр.
        let (width, height, sw_fmt) = unsafe {
            let f = &*src;
            let hwfc = f.hw_frames_ctx;
            let fmt = if !hwfc.is_null() {
                // SAFETY: hw_frames_ctx валиден (создан декодером).
                let fctx = &*((*hwfc).data as *const av::AVHWFramesContext);
                fctx.sw_format as c_int
            } else {
                f.format
            };
            (f.width, f.height, fmt)
        };
        if width <= 0 || height <= 0 {
            return Err(AvError::new(-1, "нулевые размеры hw-кадра"));
        }

        let idx = self.allocate(width, height, sw_fmt)?;
        let slot_frame = self.entries[idx].frame.as_mut().expect("слот пула выделен");

        // Новый владелец разделяет буфер слота; перенос идёт прямо в буфер.
        // SAFETY: slot_frame валиден (выделен пулом), ref — корректная операция.
        let mut dst = unsafe { ffi::AvFrame::ref_from(slot_frame.as_mut_ptr()) }?;
        // SAFETY: dst и src валидны; перенос выполняется libavutil.
        let code = unsafe { av::av_hwframe_transfer_data(dst.as_mut_ptr(), src, 0) };
        if code < 0 {
            // Слот занят без кадра-потребителя: вернуть сразу.
            self.entries[idx].busy = false;
            return Err(AvError::new(code, "av_hwframe_transfer_data"));
        }
        // Копирование свойств (pts/pkt_dts/duration/SAR/цвет + side data:
        // поворот, HDR-метаданные — документация frame.h: «Side data is also
        // copied»). Ошибка не фатальна, но свойства терять нельзя — лог.
        // SAFETY: dst/src валидны (копирование метаданных).
        let props = unsafe { av::av_frame_copy_props(dst.as_mut_ptr(), src) };
        if props < 0 {
            tracing::warn!(
                target: "video",
                code = props,
                "hwaccel: av_frame_copy_props не удался (pts/HDR side data потеряны)"
            );
        }
        Ok((
            dst,
            PoolSlot {
                idx,
                owner: PoolReturn(self.return_tx.clone()),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Платформенный выбор бэкенда: Linux — VAAPI, Windows — D3D11VA.
    #[test]
    fn backend_matches_platform() {
        #[cfg(target_os = "linux")]
        assert_eq!(detect_backend(), HwaccelBackend::VaApi);
        #[cfg(target_os = "windows")]
        assert_eq!(detect_backend(), HwaccelBackend::D3d11Va);
        assert_eq!(
            preferred_device_type(),
            match detect_backend() {
                HwaccelBackend::VaApi => av::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                HwaccelBackend::D3d11Va => av::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
                HwaccelBackend::None => av::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE,
            }
        );
    }

    /// Программные форматы не считаются аппаратными, VA/D3D11 — считаются.
    #[test]
    fn hw_format_detection() {
        assert!(!is_hw_format(
            av::AVPixelFormat::AV_PIX_FMT_YUV420P as c_int
        ));
        assert!(!is_hw_format(av::AVPixelFormat::AV_PIX_FMT_NV12 as c_int));
        assert!(!is_hw_format(-1));
        #[cfg(target_os = "linux")]
        assert!(is_hw_format(av::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int));
        #[cfg(target_os = "windows")]
        assert!(is_hw_format(av::AVPixelFormat::AV_PIX_FMT_D3D11 as c_int));
    }

    /// Индексы слотов стабильны: занятые слоты не смещаются при росте пула
    /// и смене геометрии (`PoolSlot::idx` у потребителей обязан оставаться
    /// валидным), свободные слоты чужой геометрии перевыделяются на месте.
    #[test]
    fn pool_indices_stable_across_geometry_change() {
        let mut pool = HwFramePool::new();
        let nv12 = av::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
        let a = pool.allocate(64, 64, nv12).expect("allocate a");
        let b = pool.allocate(64, 64, nv12).expect("allocate b");
        let c = pool.allocate(32, 32, nv12).expect("allocate c");
        assert_eq!((a, b, c), (0, 1, 2));

        // Возврат слотов a и b (потребитель отбросил кадры).
        pool.entries[a].busy = false;
        pool.entries[b].busy = false;

        // Новая геометрия перевыделяет первый свободный слот НА МЕСТЕ.
        let d = pool.allocate(48, 48, nv12).expect("allocate d");
        assert_eq!(d, a, "переиспользование свободного слота той же позиции");
        assert_eq!(pool.entries.len(), 3, "вектор не компактируется");

        // Прежний слот b (64x64) сохранился и снова выдаётся как есть.
        let e = pool.allocate(64, 64, nv12).expect("allocate e");
        assert_eq!(e, b);
        // Слот c (32x32) не тронут.
        assert!(pool.entries[c].frame.is_some());
    }

    /// Нехватка слотов не является ошибкой: пул растёт лениво под максимум
    /// одновременно живых кадров (откат на софт из-за пула невозможен).
    #[test]
    fn pool_grows_without_errors_under_pressure() {
        let mut pool = HwFramePool::new();
        let nv12 = av::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
        // 12 «живых» кадров (больше кадровой очереди сессии) — все успешны.
        let mut slots = Vec::new();
        for i in 0..12 {
            slots.push(pool.allocate(64, 64, nv12).expect("allocate под давлением"));
            assert_eq!(slots[i], i);
        }
        assert_eq!(pool.entries.len(), 12);
        // Все заняты — новая аллокация снова успешна (новый слот).
        assert_eq!(pool.allocate(64, 64, nv12).expect("allocate сверх"), 12);
    }
}
