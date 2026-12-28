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
//! гонок: если снимок ещё держит буфер, слот получает новое хранилище.
//!
//! Если аппаратный декодер даёт сбой на конкретном кодеке/профиле во время
//! воспроизведения (ошибка переноса, устойчивые ошибки декодирования),
//! видео-конвейер переоткрывает декодер из копии параметров потока уже без
//! hw-acceleration — см. [`crate::media::video_dec::video_thread`].

use core::ffi::c_int;
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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
    let preferred = find_hw_config(codec).map(|config| unsafe { (*config).pix_fmt });
    // SAFETY: libavcodec завершает список форматов AV_PIX_FMT_NONE.
    unsafe { select_format(formats, preferred) }
}

/// При повторном вызове get_format после отказа устройства список может
/// начинаться с формата другого аппаратного бэкенда.
unsafe fn select_format(
    mut formats: *const av::AVPixelFormat,
    preferred: Option<av::AVPixelFormat>,
) -> av::AVPixelFormat {
    let mut software = av::AVPixelFormat::AV_PIX_FMT_NONE;
    loop {
        // SAFETY: передан список форматов до AV_PIX_FMT_NONE включительно.
        let fmt = unsafe { *formats };
        if fmt == av::AVPixelFormat::AV_PIX_FMT_NONE {
            return software;
        }
        if Some(fmt) == preferred {
            return fmt;
        }
        if software == av::AVPixelFormat::AV_PIX_FMT_NONE
            && let Some(desc) = unsafe { av::av_pix_fmt_desc_get(fmt).as_ref() }
            && desc.flags & av::AV_PIX_FMT_FLAG_HWACCEL as u64 == 0
        {
            software = fmt;
        }
        formats = unsafe { formats.add(1) };
    }
}

/// Настроить аппаратное декодирование на контексте ДО `avcodec_open2`:
/// `get_format` + `hw_device_ctx`. Возвращает `false`, если конфигурация
/// недоступна (нет hw-конфига у кодека или устройство не создаётся) —
/// вызывающий бесшовно открывает программный декодер.
fn attach(ctx: *mut av::AVCodecContext, keep: &Cell<Option<DeviceLease>>) -> bool {
    if detect_backend() == HwaccelBackend::None {
        return false;
    }
    // SAFETY: контекст выделен avcodec_alloc_context3 (ещё не открыт).
    let codec = unsafe { (*ctx).codec };
    let Some(_config) = find_hw_config(codec) else {
        tracing::debug!(target: "video", backend = backend_name(), "hwaccel: конфигурация кодека не найдена");
        return false;
    };
    // FFmpeg can skip virtual DRM nodes during automatic probing (notably
    // vgem under WSLg). Only override discovery for an explicit Linux device.
    #[cfg(target_os = "linux")]
    let node = std::env::var_os("KOMA_VAAPI_DEVICE")
        .filter(|s| !s.is_empty())
        .and_then(|s| std::ffi::CString::new(s.as_encoded_bytes()).ok());
    #[cfg(target_os = "linux")]
    let device = node.as_ref().map_or(core::ptr::null(), |s| s.as_ptr());
    #[cfg(not(target_os = "linux"))]
    let device = core::ptr::null();
    let mut device_ref: *mut av::AVBufferRef = core::ptr::null_mut();
    crate::prof::mark_once("video: native device creation started");
    // SAFETY: valid out parameter. The optional CString outlives this call.
    let code = unsafe {
        av::av_hwdevice_ctx_create(
            &mut device_ref,
            preferred_device_type(),
            device,
            core::ptr::null_mut(),
            0,
        )
    };
    crate::prof::mark_once("video: native device creation returned");
    if code < 0 || device_ref.is_null() {
        tracing::info!(
            target: "video",
            backend = backend_name(),
            code,
            "hwaccel: устройство недоступно (откат на программный декодер)"
        );
        return false;
    }

    // A cancelled or failed codec open can drop its last context on this
    // thread. Retain the VA driver through the opener's native TLS teardown,
    // just as for decode workers. The joiner drops this independent reference.
    if detect_backend() == HwaccelBackend::VaApi {
        // SAFETY: av_hwdevice_ctx_create returned an owned reference above.
        let codec_ref = unsafe { av::av_buffer_ref(device_ref) };
        keep.set(Some(DeviceLease(device_ref)));
        if codec_ref.is_null() {
            return false;
        }
        device_ref = codec_ref;
    }

    // SAFETY: свежий контекст до avcodec_open2. По контракту avcodec.h
    // libavcodec принимает владение исходной ссылкой. AvCodecCtx освобождает
    // контекст также при ошибке avcodec_open2.
    unsafe {
        (*ctx).get_format = Some(hw_get_format);
        (*ctx).hw_device_ctx = device_ref;
        // Mesa's D3D12 VA bridge crashed during concurrent H.264 frame
        // submission, also with standalone FFmpeg. Serialize this bridge
        // only. A software retry gets its own auto-threaded context.
        #[cfg(target_os = "linux")]
        if std::env::var_os("LIBVA_DRIVER_NAME").as_deref() == Some(std::ffi::OsStr::new("d3d12")) {
            (*ctx).thread_count = 1;
        }
    }
    tracing::info!(target: "video", backend = backend_name(), "hwaccel: устройство настроено");
    true
}

// Driver calls cannot be forcibly interrupted. Retain the single in-flight
// worker (including a late destructor) until it exits. Other opens use SW.
type DeviceWorker<L> = Mutex<Option<JoinHandle<Option<L>>>>;
static DEVICE_OPEN: DeviceWorker<DeviceLease> = Mutex::new(None);
const DEVICE_BUDGET: Duration = Duration::from_millis(1500);

/// Keep the VA display alive until the decode thread, including native
/// thread-local destructors, has exited. Mesa D3D12 can otherwise unload
/// libd3d12core on the last codec release and jump into unmapped code.
pub(super) struct DeviceLease(*mut av::AVBufferRef);

// SAFETY: owns a separate FFmpeg reference. Only unref is performed on
// the joining thread. AVBuffer reference operations are thread-safe.
unsafe impl Send for DeviceLease {}

impl Drop for DeviceLease {
    fn drop(&mut self) {
        // SAFETY: unique reference from av_hwdevice_ctx_create or av_buffer_ref.
        unsafe { av::av_buffer_unref(&mut self.0) };
    }
}

pub(super) fn lease_device(codec: &ffi::AvCodecCtx) -> std::io::Result<Option<DeviceLease>> {
    if detect_backend() != HwaccelBackend::VaApi {
        return Ok(None);
    }
    // SAFETY: the demuxer still exclusively owns this open codec.
    let device = unsafe { (*codec.as_ptr()).hw_device_ctx };
    if device.is_null() {
        return Ok(None);
    }
    // SAFETY: the codec retains its reference throughout this call.
    let reference = unsafe { av::av_buffer_ref(device) };
    if reference.is_null() {
        return Err(std::io::ErrorKind::OutOfMemory.into());
    }
    Ok(Some(DeviceLease(reference)))
}

/// Called by the shutdown reaper after the last demux worker has exited.
pub(super) fn finish_device_open() -> bool {
    let worker = DEVICE_OPEN.lock().unwrap_or_else(|e| e.into_inner()).take();
    worker.is_none_or(|handle| handle.join().is_ok())
}

fn try_hardware<T: Send + 'static, L: Send + 'static>(
    slot: &DeviceWorker<L>,
    quit: &AtomicBool,
    budget: Duration,
    open: impl FnOnce(&Cell<Option<L>>) -> Result<T, AvError> + Send + 'static,
) -> Result<T, AvError> {
    let start = Instant::now();
    let mut worker = slot
        .try_lock()
        .map_err(|_| AvError::new(-1, "hw open busy"))?;
    if worker.as_ref().is_some_and(|h| !h.is_finished()) {
        return Err(AvError::new(-1, "previous hw open still running"));
    }
    if quit.load(Ordering::Acquire) {
        return Err(AvError::new(-1, "hw open cancelled"));
    }
    // Join and release any prior lease on the new worker, inside the open
    // deadline. Even a finished Rust thread may still be running native TLS.
    // Keep ownership in the slot if spawning the successor fails.
    let (release, retired) = crossbeam_channel::bounded::<Option<JoinHandle<Option<L>>>>(1);
    // Rendezvous: after timeout the worker itself drops any late context.
    let (tx, rx) = crossbeam_channel::bounded(0);
    let successor = std::thread::Builder::new()
        .name("video-device".into())
        .spawn(move || {
            if let Ok(Some(done)) = retired.recv() {
                let _ = done.join();
                // Native TLS cleanup and releasing the last device lease may
                // outlive the caller. Don't enter another driver call then.
                // The caller owns the only sender until it returns.
                if matches!(retired.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)) {
                    return None;
                }
                if start.elapsed() >= budget {
                    let _ = tx.send(Err(AvError::new(-1, "hw open timeout")));
                    return None;
                }
            }
            let keep = Cell::new(None);
            if tx.send(open(&keep)).is_err() {
                tracing::debug!(target: "video", elapsed_ms = start.elapsed().as_millis() as u64, "discarded late hw open");
            }
            keep.into_inner()
        })
        .map_err(|e| AvError::new(-1, &e.to_string()))?;
    let _ = release.send(worker.replace(successor));
    loop {
        if quit.load(Ordering::Acquire) {
            return Err(AvError::new(-1, "hw open cancelled"));
        }
        let left = budget.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err(AvError::new(-1, "hw open timeout"));
        }
        match rx.recv_timeout(left.min(Duration::from_millis(20))) {
            Ok(result) => return result,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return Err(AvError::new(-1, "hw worker failed"));
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Installed Media Foundation transforms return CPU frames. They never use
/// FFmpeg's D3D11VA device or its transfer pool, even with HW enabled.
pub(super) fn system_decoder(id: av::AVCodecID) -> Option<&'static str> {
    if !cfg!(all(windows, feature = "windows-system-codecs")) {
        return None;
    }
    match id {
        av::AVCodecID::AV_CODEC_ID_H264 => Some("h264_koma"),
        av::AVCodecID::AV_CODEC_ID_HEVC => Some("hevc_koma"),
        av::AVCodecID::AV_CODEC_ID_AAC => Some("aac_koma"),
        _ => None,
    }
}

pub(super) fn decoder_error(id: av::AVCodecID, code: c_int, operation: &str) -> AvError {
    let hint = match system_decoder(id) {
        Some("h264_koma") => {
            "H.264 требует 8 бит и профиль Baseline, Main или High. Hi10P не поддерживается."
        }
        Some("hevc_koma") => {
            "HEVC требует Main или Main 10. Проверьте наличие HEVC Video Extensions в Windows."
        }
        Some("aac_koma") => "Проверьте профиль и число каналов AAC. Попробуйте AAC-LC стерео.",
        _ => return AvError::new(code, operation),
    };
    let reason = match code {
        av::AVERROR_DECODER_NOT_FOUND => "Нет совместимого декодера",
        av::AVERROR_PATCHWELCOME => "Неподдерживаемый профиль",
        av::AVERROR_INVALIDDATA => "Некорректные данные потока",
        _ => "Ошибка системного декодера",
    };
    AvError {
        code,
        message: format!(
            "{reason} Windows Media Foundation. {hint} Для Windows N проверьте Media Feature Pack. ({operation})"
        ),
    }
}

/// Флаг показывает, настроено ли устройство. Фактический формат
/// определяется позже, при получении кадра.
pub fn open_decoder(
    params: &mut ffi::AvCodecParams,
    time_base: av::AVRational,
    quit: &AtomicBool,
) -> Result<(ffi::AvCodecCtx, bool), AvError> {
    // SAFETY: params owns these codec parameters for the entire call.
    if system_decoder(unsafe { (*params.as_mut_ptr()).codec_id }).is_some() {
        let ctx = ffi::AvCodecCtx::open_decoder_par(params.as_mut_ptr(), time_base, None)?;
        return Ok((ctx, false));
    }
    // SAFETY: deep-copy a valid owned parameter set before starting the
    // worker. The original remains exclusive to the demux/SW path.
    let mut owned = unsafe { ffi::AvCodecParams::copy_from_stream(params.as_mut_ptr()) }?;
    let start = Instant::now();
    let result = try_hardware(&DEVICE_OPEN, quit, DEVICE_BUDGET, move |keep| {
        ffi::AvCodecCtx::open_decoder_par(
            owned.as_mut_ptr(),
            time_base,
            Some(&|ctx| attach(ctx, keep)),
        )
    });
    if quit.load(Ordering::Acquire) {
        return Err(AvError::new(-1, "video open cancelled"));
    }
    match result {
        Ok(ctx) => Ok((ctx, true)),
        Err(hw_err) => {
            tracing::info!(
                target: "video",
                error = %hw_err,
                backend = backend_name(),
                elapsed_ms = start.elapsed().as_millis() as u64,
                "hwaccel: открытие hw-декодера не удалось, откат на программный"
            );
            let ctx = ffi::AvCodecCtx::open_decoder_par(params.as_mut_ptr(), time_base, None)?;
            Ok((ctx, false))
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
            if let Some(frame) = &mut entry.frame {
                // A snapshot can retain a buffer reference after PoolSlot drops.
                // Replace shared storage below instead of writing through it.
                if unsafe { av::av_frame_is_writable(frame.as_mut_ptr()) } == 0 {
                    continue;
                }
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

    /// hwcontext.h требует буфер на всю поверхность, даже если доступна
    /// лишь её видимая часть. В слоте сохраняем полные размеры для повторного
    /// использования, в ссылке для передачи — размеры исходного AVFrame.
    fn reserve(
        &mut self,
        width: c_int,
        height: c_int,
        sw_fmt: av::AVPixelFormat,
        visible: (c_int, c_int),
    ) -> Result<(ffi::AvFrame, PoolSlot), AvError> {
        if !(1..=width).contains(&visible.0)
            || !(1..=height).contains(&visible.1)
            || sw_fmt == av::AVPixelFormat::AV_PIX_FMT_NONE
        {
            return Err(AvError::new(-1, "неверные параметры hw-кадра"));
        }
        self.collect();
        let idx = self.allocate(width, height, sw_fmt as c_int)?;
        // Return the slot on every error, including failed references and metadata.
        let slot = PoolSlot {
            idx,
            owner: PoolReturn(self.return_tx.clone()),
        };
        let slot_frame = self.entries[idx]
            .frame
            .as_mut()
            .ok_or_else(|| AvError::new(-1, "пустой слот hw-пула"))?;

        // Новый владелец разделяет буфер слота; перенос идёт прямо в буфер.
        // SAFETY: slot_frame валиден (выделен пулом), ref — корректная операция.
        let mut dst = unsafe { ffi::AvFrame::ref_from(slot_frame.as_mut_ptr()) }?;
        // SAFETY: собственный заголовок, видимые размеры проверены выше.
        unsafe {
            (*dst.as_mut_ptr()).width = visible.0;
            (*dst.as_mut_ptr()).height = visible.1;
        }
        Ok((dst, slot))
    }

    /// Перенести аппаратный кадр в системную память (NV12/P010).
    pub fn transfer(&mut self, frame: &ffi::AvFrame) -> Result<(ffi::AvFrame, PoolSlot), AvError> {
        let src = frame.as_ptr();
        // SAFETY: frame удерживает AVFrame и его ссылку на AVHWFramesContext.
        let f = unsafe { &*src };
        let context = unsafe { f.hw_frames_ctx.as_ref() }
            .and_then(|buf| unsafe { buf.data.cast::<av::AVHWFramesContext>().as_ref() })
            .ok_or_else(|| AvError::new(-1, "у кадра отсутствует hw_frames_ctx"))?;
        let (mut dst, slot) = self.reserve(
            context.width,
            context.height,
            context.sw_format,
            (f.width, f.height),
        )?;
        // SAFETY: dst и src валидны; перенос выполняется libavutil.
        let code = unsafe { av::av_hwframe_transfer_data(dst.as_mut_ptr(), src, 0) };
        if code < 0 {
            return Err(AvError::new(code, "av_hwframe_transfer_data"));
        }
        // Копирование свойств (pts/pkt_dts/duration/SAR/цвет + side data:
        // поворот, HDR-метаданные — документация frame.h: «Side data is also
        // copied»). Не публикуем кадр без метаданных цвета.
        // SAFETY: dst/src валидны (копирование метаданных).
        let props = unsafe { av::av_frame_copy_props(dst.as_mut_ptr(), src) };
        if props < 0 {
            return Err(AvError::new(props, "av_frame_copy_props"));
        }
        Ok((dst, slot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_policy_is_scoped_to_the_public_windows_runtime() {
        use av::AVCodecID::*;
        assert_eq!(system_decoder(AV_CODEC_ID_FLAC), None);
        assert_eq!(system_decoder(AV_CODEC_ID_AV1), None);
        assert_eq!(system_decoder(AV_CODEC_ID_VP9), None);
        let public = cfg!(all(windows, feature = "windows-system-codecs"));
        for (id, name, hint) in [
            (AV_CODEC_ID_H264, "h264_koma", "Hi10P"),
            (AV_CODEC_ID_HEVC, "hevc_koma", "HEVC Video Extensions"),
            (AV_CODEC_ID_AAC, "aac_koma", "AAC-LC"),
        ] {
            assert_eq!(system_decoder(id), public.then_some(name));
            let err = decoder_error(id, av::AVERROR_DECODER_NOT_FOUND, "open");
            if public {
                assert!(err.message.contains(hint));
                assert!(err.message.contains("Media Feature Pack"));
                crate::media::ffmpeg_lazy::FfmpegRuntime::get().unwrap();
                // SAFETY: FFmpeg decoder descriptors and names are static.
                let decoder = unsafe { av::avcodec_find_decoder(id) };
                assert!(!decoder.is_null());
                assert_eq!(
                    unsafe { std::ffi::CStr::from_ptr((*decoder).name) }.to_bytes(),
                    name.as_bytes()
                );
            } else {
                assert_eq!(err.message, "open");
            }
        }
    }

    #[test]
    fn late_device_is_owned_until_return_and_switches_skip_busy_driver() {
        let worker: DeviceWorker<()> = Mutex::new(None);
        let quit = AtomicBool::new(false);
        let (release, gate) = crossbeam_channel::bounded(1);
        let (finished, observed) = crossbeam_channel::bounded(1);
        struct Device(crossbeam_channel::Sender<()>);
        impl Drop for Device {
            fn drop(&mut self) {
                self.0.send(()).expect("late device destroyed");
            }
        }
        let late = try_hardware(&worker, &quit, Duration::from_millis(10), move |_| {
            gate.recv().expect("release simulated driver");
            Ok(Device(finished))
        });
        assert!(late.err().expect("deadline").message.contains("timeout"));
        for _ in 0..10 {
            let busy = try_hardware(&worker, &quit, DEVICE_BUDGET, |_| Ok(()));
            assert!(busy.unwrap_err().message.contains("still running"));
        }
        assert!(observed.try_recv().is_err());
        release.send(()).unwrap();
        observed
            .recv_timeout(DEVICE_BUDGET)
            .expect("late result dropped");
        worker.lock().unwrap().take().unwrap().join().unwrap();
        assert_eq!(
            try_hardware(&worker, &quit, DEVICE_BUDGET, |_| Ok(42)).unwrap(),
            42
        );
        worker.lock().unwrap().take().unwrap().join().unwrap();
    }

    #[test]
    fn cancellation_during_previous_lease_release_skips_new_open() {
        struct Lease(std::sync::Arc<AtomicBool>, crossbeam_channel::Receiver<()>);
        impl Drop for Lease {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
                self.1.recv_timeout(DEVICE_BUDGET).unwrap();
            }
        }
        let quit = std::sync::Arc::new(AtomicBool::new(false));
        let (release, gate) = crossbeam_channel::bounded(1);
        let lease = Lease(quit.clone(), gate);
        let previous = std::thread::spawn(move || Some(lease));
        let start = Instant::now();
        while !previous.is_finished() {
            assert!(start.elapsed() < DEVICE_BUDGET);
            std::thread::yield_now();
        }
        let worker = Mutex::new(Some(previous));
        let result = try_hardware(&worker, &quit, DEVICE_BUDGET, |_| -> Result<(), AvError> {
            panic!("cancelled successor entered the driver")
        });
        assert!(result.unwrap_err().message.contains("cancelled"));
        release.send(()).unwrap();
        assert!(
            worker
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .join()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn cancelled_opener_keeps_lease_until_join() {
        let worker = Mutex::new(None);
        let quit = std::sync::Arc::new(AtomicBool::new(false));
        let cancel = quit.clone();
        let lease = std::sync::Arc::new(());
        let probe = std::sync::Arc::downgrade(&lease);
        let (release, gate) = crossbeam_channel::bounded(1);
        let result = try_hardware(&worker, &quit, DEVICE_BUDGET, move |keep| {
            keep.set(Some(lease));
            cancel.store(true, Ordering::Release);
            gate.recv().unwrap();
            Ok(())
        });
        assert!(result.unwrap_err().message.contains("cancelled"));
        release.send(()).unwrap();
        let retired = worker.lock().unwrap().take().unwrap().join().unwrap();
        assert!(probe.upgrade().is_some());
        drop(retired);
        assert!(probe.upgrade().is_none());
    }

    #[test]
    fn cancelled_device_does_not_wait_for_native_call_or_publish_it() {
        let worker: DeviceWorker<()> = Mutex::new(None);
        let quit = std::sync::Arc::new(AtomicBool::new(false));
        let cancel = quit.clone();
        let (release, gate) = crossbeam_channel::bounded(1);
        let result = try_hardware(&worker, &quit, DEVICE_BUDGET, move |_| {
            cancel.store(true, Ordering::Release);
            gate.recv().expect("release simulated driver");
            Ok(())
        });
        assert!(result.unwrap_err().message.contains("cancelled"));
        release.send(()).unwrap();
        worker.lock().unwrap().take().unwrap().join().unwrap();
        assert!(try_hardware(&worker, &quit, DEVICE_BUDGET, |_| Ok(())).is_err());
        assert!(worker.lock().unwrap().is_none());
    }

    #[test]
    fn device_and_codec_open_failures_preserve_error() {
        for stage in ["av_hwdevice_ctx_create", "avcodec_open2"] {
            let worker: DeviceWorker<()> = Mutex::new(None);
            let fail = try_hardware(&worker, &AtomicBool::new(false), DEVICE_BUDGET, move |_| {
                Err::<(), _>(AvError::new(-22, stage))
            })
            .unwrap_err();
            assert_eq!(fail.message, stage);
            worker.lock().unwrap().take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn device_fallback_skips_other_hardware_formats() {
        use av::AVPixelFormat::*;
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mixed = [
            AV_PIX_FMT_CUDA,
            AV_PIX_FMT_YUV420P,
            AV_PIX_FMT_D3D11,
            AV_PIX_FMT_NONE,
        ];
        let hw_only = [AV_PIX_FMT_CUDA, AV_PIX_FMT_NONE];
        // SAFETY: оба массива завершены AV_PIX_FMT_NONE.
        unsafe {
            assert_eq!(
                select_format(mixed.as_ptr(), Some(AV_PIX_FMT_D3D11)),
                AV_PIX_FMT_D3D11
            );
            assert_eq!(
                select_format(mixed.as_ptr(), Some(AV_PIX_FMT_VAAPI)),
                AV_PIX_FMT_YUV420P
            );
            assert_eq!(select_format(hw_only.as_ptr(), None), AV_PIX_FMT_NONE);
        }
    }

    #[test]
    fn transfer_uses_surface_storage_and_visible_dimensions() {
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mut pool = HwFramePool::new();
        let fmt = av::AVPixelFormat::AV_PIX_FMT_P010LE;
        assert!(pool.transfer(&ffi::AvFrame::new()).is_err());
        assert!(pool.reserve(320, 256, fmt, (321, 194)).is_err());
        let (frame, slot) = pool.reserve(320, 256, fmt, (258, 194)).expect("padded");
        // SAFETY: frame удерживает оба плана, включая строки выравнивания.
        let f = unsafe { &*frame.as_ptr() };
        assert_eq!((f.width, f.height), (258, 194));
        assert!(f.linesize[0] >= 640 && f.linesize[1] >= 640);
        let data = f.data[0];
        drop((frame, slot));
        let (full, _) = pool.reserve(320, 256, fmt, (320, 256)).expect("reuse");
        let f = unsafe { &*full.as_ptr() };
        assert_eq!((f.width, f.height), (320, 256));
        assert_eq!(f.data[0], data);
        assert_eq!(pool.entries.len(), 1);
    }

    #[test]
    fn snapshot_keeps_its_buffer_when_slot_is_reused() {
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mut pool = HwFramePool::new();
        let fmt = av::AVPixelFormat::AV_PIX_FMT_P010LE;
        let (mut frame, slot) = pool.reserve(64, 64, fmt, (64, 64)).expect("allocate");
        // SAFETY: each write targets the first allocated byte before publication.
        unsafe { *(*frame.as_ptr()).data[0] = 17 };
        let snapshot = unsafe { ffi::AvFrame::ref_from(frame.as_mut_ptr()) }.expect("snapshot");
        drop((frame, slot));
        let (reused, _slot) = pool.reserve(64, 64, fmt, (64, 64)).expect("reuse");
        assert_eq!(pool.entries.len(), 1);
        unsafe {
            *(*reused.as_ptr()).data[0] = 23;
            assert_eq!(*(*snapshot.as_ptr()).data[0], 17);
        }
    }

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
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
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
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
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
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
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
