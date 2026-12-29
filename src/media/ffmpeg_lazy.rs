//! Ленивая инициализация FFmpeg + общие RAII-обёртки над `libav*`.
//!
//! Инвариант (AGENT.md №2): при старте приложения и при открытии изображений
//! или аудио, поддерживаемого symphonia, FFmpeg НЕ инициализируется. Вся
//! работа с `libav*` разрешена только после первого успешного обращения к
//! [`FfmpegRuntime::get`] (изображения и symphonia-аудио его не вызывают).
//!
//! [`ffi`] — минимальные RAII-обёртки (`AVFormatContext`/`AVCodecContext`/
//! `AVFrame`/`AVPacket`/`SwrContext`) с корректным порядком уничтожения,
//! общие для аудио-фолбэка (`audio_dec`) и видео-конвейера (`video_dec`).

use std::ffi::c_int;
use std::sync::OnceLock;

/// AVERROR_EOF (libavutil/error.h: `FFERRTAG('E','O','F',' ')`). Макрос в
/// биндинги bindgen не попадает — значение зафиксировано по заголовку.
pub const AVERROR_EOF: c_int = -541478725;

/// AVERROR(EAGAIN): повторить позже (пустой декодер/очередь).
pub const AVERROR_EAGAIN: c_int = -(libc::EAGAIN as c_int);

/// AV_NOPTS_VALUE (libavutil: `((int64_t)UINT64_C(0x8000000000000000))`) —
/// «штамп времени неизвестен».
pub const AV_NOPTS_VALUE: i64 = i64::MIN;

pub struct FfmpegRuntime {
    /// Диагностика: доступность сетевой подсистемы (используется в тестах).
    #[allow(dead_code)]
    pub network_init_done: bool,
}

static FFMPEG: OnceLock<Result<FfmpegRuntime, String>> = OnceLock::new();

/// Точка входа в FFmpeg: первый вызов инициализирует `libav*` (строго один
/// раз, потокобезопасно через `OnceLock`). Ошибка инициализации кешируется —
/// повторные вызовы не пытаются снова.
impl FfmpegRuntime {
    pub fn get() -> Result<&'static FfmpegRuntime, &'static str> {
        FFMPEG
            .get_or_init(|| {
                let t0 = std::time::Instant::now();
                // Логи libav* идут в stderr на уровне C-библиотеки. Порог
                // FATAL: ошибки/предупреждения декодеров («Could not find
                // ref with POC», «Skipping invalid undecodable NALU»,
                // «Could not update timestamps») на несовместимых с hw
                // потоках сыпали сотнями строк в консоль. Диагностика не
                // теряется: конвейер логирует свои ошибки (send/receive,
                // откат, регрессии PTS) через tracing с кодами возврата.
                unsafe { ffmpeg_sys_next::av_log_set_level(ffmpeg_sys_next::AV_LOG_FATAL) };

                // Сетевая подсистема нужна только сетевым протоколам; для
                // локальных файлов безопасна. Код запоминаем для диагностики.
                let code = unsafe { ffmpeg_sys_next::avformat_network_init() };
                tracing::debug!(target: "media", code, "ffmpeg: инициализация (avformat_network_init)");
                crate::prof::mark_once("ffmpeg: ленивая инициализация libav* (OnceLock)");
                tracing::info!(target: "media", elapsed_ms = t0.elapsed().as_millis() as u64, "ffmpeg: инициализация завершена");
                Result::<_, String>::Ok(FfmpegRuntime {
                    network_init_done: code >= 0,
                })
            })
            .as_ref()
            .map_err(|e| e.as_str())
    }
}

/// Человекочитаемая ошибка libav* с кодом.
#[derive(Debug, thiserror::Error)]
#[error("ffmpeg ({code}): {message}")]
pub struct AvError {
    pub code: c_int,
    pub message: String,
}

impl AvError {
    /// Обернуть отрицательный код libav* (например, возвращённый
    /// `av_read_frame`/`avcodec_*`).
    pub fn new(code: c_int, context: &str) -> Self {
        Self {
            code,
            message: context.to_string(),
        }
    }

    #[allow(dead_code)] // используется тестами/будущими пассами
    pub fn is_eof(&self) -> bool {
        self.code == AVERROR_EOF
    }
}

pub mod ffi {
    //! RAII-обёртки libav*. Объекты владеют хэндлами эксклюзивно и передаются
    //! между потоками по значению (без конкурентного доступа) — поэтому `Send`.

    use core::ffi::c_int;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use super::{AVERROR_EOF, AvError};
    use crate::media::ffmpeg_lazy::AVERROR_EAGAIN;
    use crate::media::hwaccel;
    use ffmpeg_sys_next as av;

    pub struct IoInterrupt {
        pub quit: Arc<AtomicBool>,
        pub requested: Arc<AtomicU64>,
        pub reading: AtomicU64,
    }

    unsafe extern "C" fn interrupt_io(opaque: *mut core::ffi::c_void) -> c_int {
        // SAFETY: AvFormat owns the Arc until avformat_close_input returns.
        // No borrow of demux state or allocation in this native callback.
        let state = unsafe { &*opaque.cast::<IoInterrupt>() };
        c_int::from(
            state.quit.load(Ordering::Acquire)
                || state.requested.load(Ordering::Acquire) != state.reading.load(Ordering::Acquire),
        )
    }

    /// `AVFormatContext` + `avformat_close_input`.
    pub struct AvFormat {
        ptr: *mut av::AVFormatContext,
        _interrupt: Option<Arc<IoInterrupt>>,
    }

    // SAFETY: владение эксклюзивное; libav-контексты используются только
    // из потока-владельца (передача по значению).
    unsafe impl Send for AvFormat {}

    impl AvFormat {
        /// Открыть файл (`avformat_open_input` + `avformat_find_stream_info`).
        pub fn open(path: &Path) -> Result<Self, AvError> {
            Self::open_with_interrupt(path, None)
        }

        pub fn open_with_interrupt(
            path: &Path,
            interrupt: Option<Arc<IoInterrupt>>,
        ) -> Result<Self, AvError> {
            // Строго после FfmpegRuntime::get (инвариант №2).
            debug_assert!(super::super::ffmpeg_lazy::FfmpegRuntime::get().is_ok());
            let cpath = match path.to_str() {
                Some(p) => match std::ffi::CString::new(p) {
                    Ok(c) => c,
                    Err(_) => return Err(AvError::new(-1, "путь не является валидной C-строкой")),
                },
                None => return Err(AvError::new(-1, "путь не является валидным UTF-8")),
            };
            let mut ptr: *mut av::AVFormatContext = core::ptr::null_mut();
            if let Some(state) = &interrupt {
                // SAFETY: avformat_open_input accepts a preallocated context
                // and frees it on error. Set the callback before opening I/O.
                ptr = unsafe { av::avformat_alloc_context() };
                if ptr.is_null() {
                    return Err(AvError::new(-1, "avformat_alloc_context"));
                }
                unsafe {
                    (*ptr).interrupt_callback = av::AVIOInterruptCB {
                        callback: Some(interrupt_io),
                        opaque: Arc::as_ptr(state).cast_mut().cast(),
                    };
                }
            }
            // SAFETY: cpath — валидная C-строка; ps — корректный out-параметр.
            let code = unsafe {
                av::avformat_open_input(
                    &mut ptr,
                    cpath.as_ptr(),
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            };
            if code < 0 {
                return Err(AvError::new(code, "avformat_open_input"));
            }
            // SAFETY: ptr валиден после успешного open_input.
            let code = unsafe { av::avformat_find_stream_info(ptr, core::ptr::null_mut()) };
            if code < 0 {
                unsafe { av::avformat_close_input(&mut ptr) };
                return Err(AvError::new(code, "avformat_find_stream_info"));
            }
            Ok(Self {
                ptr,
                _interrupt: interrupt,
            })
        }

        pub fn as_mut_ptr(&mut self) -> *mut av::AVFormatContext {
            self.ptr
        }

        pub fn as_ptr(&self) -> *const av::AVFormatContext {
            self.ptr
        }

        /// Длительность контейнера в микросекундах (AV_TIME_BASE), если известна.
        pub fn duration_us(&self) -> Option<u64> {
            // SAFETY: чтение поля валидного контекста.
            let d = unsafe { (*self.ptr).duration };
            if d >= 0 {
                Some(u64::try_from(d).ok()?) // AV_TIME_BASE == 1_000_000 (мкс)
            } else {
                None
            }
        }

        /// Индекс лучшего потока заданного типа (`av_find_best_stream`).
        pub fn best_stream(&self, media_type: av::AVMediaType) -> Result<usize, AvError> {
            // SAFETY: ptr валиден; декодер не выбираем (avcodec_find_decoder
            // выполняется отдельно по codecpar->codec_id).
            let code = unsafe {
                av::av_find_best_stream(self.ptr, media_type, -1, -1, core::ptr::null_mut(), 0)
            };
            if code < 0 {
                return Err(AvError::new(code, "av_find_best_stream: поток не найден"));
            }
            Ok(code as usize)
        }

        /// Поток по индексу (без проверки границ — вызвать только с индексом
        /// из `nb_streams`).
        ///
        /// # Safety
        /// `index < (*self.ptr).nb_streams`.
        pub unsafe fn stream(&self, index: usize) -> *mut av::AVStream {
            unsafe { *(*self.ptr).streams.add(index) }
        }

        /// Число потоков контейнера (включая субтитры и attachments).
        pub fn nb_streams(&self) -> usize {
            // SAFETY: чтение поля валидного контекста.
            let n = unsafe { (*self.ptr).nb_streams };
            usize::try_from(n).unwrap_or(0)
        }
    }

    impl Drop for AvFormat {
        fn drop(&mut self) {
            // SAFETY: единственный владелец контекста.
            unsafe { av::avformat_close_input(&mut self.ptr) };
        }
    }

    /// `AVCodecContext` + `avcodec_free_context`.
    pub struct AvCodecCtx {
        ptr: *mut av::AVCodecContext,
    }

    unsafe impl Send for AvCodecCtx {}

    impl AvCodecCtx {
        /// Создать и открыть декодер по параметрам потока.
        pub fn open_decoder(stream: *mut av::AVStream) -> Result<Self, AvError> {
            // SAFETY: `stream` — валидный AVStream открытого контекста.
            let (codecpar, time_base) = unsafe { ((*stream).codecpar, (*stream).time_base) };
            Self::open_decoder_par(codecpar, time_base, None)
        }

        /// Создать и открыть декодер по копии `AVCodecParameters`.
        ///
        /// `hw_setup` (см. [`crate::media::hwaccel`]) подключается ДО
        /// `avcodec_open2`: ставит `get_format`-коллбэк и `hw_device_ctx`.
        pub fn open_decoder_par(
            codecpar: *const av::AVCodecParameters,
            time_base: av::AVRational,
            hw_setup: Option<&dyn Fn(*mut av::AVCodecContext) -> bool>,
        ) -> Result<Self, AvError> {
            let codec_id = unsafe { (*codecpar).codec_id };
            let codec = unsafe { av::avcodec_find_decoder(codec_id) };
            if let Some(expected) = hwaccel::system_decoder(codec_id) {
                // SAFETY: avcodec_find_decoder returns a static descriptor or null.
                let name = unsafe { codec.as_ref() }.map(|codec| codec.name);
                if !name.is_some_and(|p| {
                    !p.is_null()
                        && unsafe { std::ffi::CStr::from_ptr(p) }.to_bytes() == expected.as_bytes()
                }) {
                    return Err(AvError::new(
                        -1,
                        &format!(
                            "В библиотеке FFmpeg нет нужного декодера {expected}. Переустановите Koma."
                        ),
                    ));
                }
            }
            if codec.is_null() {
                return Err(AvError::new(-1, "декодер не найден (avcodec_find_decoder)"));
            }
            // SAFETY: codec — валидный AVCodec.
            let ctx = unsafe { av::avcodec_alloc_context3(codec) };
            if ctx.is_null() {
                return Err(AvError::new(-1, "avcodec_alloc_context3"));
            }
            let mut ctx = Self { ptr: ctx };
            {
                let ptr = ctx.as_mut_ptr();
                // SAFETY: оба указателя валидны; копирует параметры в контекст.
                let code = unsafe { av::avcodec_parameters_to_context(ptr, codecpar) };
                if code < 0 {
                    return Err(AvError::new(code, "avcodec_parameters_to_context"));
                }
                // Decoder initialization and bitstream filters need the packet time base.
                unsafe {
                    (*ptr).pkt_timebase = time_base;
                    (*ptr).thread_count = 0;
                }
                // Аппаратное ускорение: get_format + hw_device_ctx (до open2).
                if let Some(setup) = hw_setup
                    && !setup(ptr)
                {
                    return Err(AvError::new(-1, "настройка hw-ускорения не удалась"));
                }
                // SAFETY: контекст настроен, декодер валиден.
                let code = unsafe { av::avcodec_open2(ptr, codec, core::ptr::null_mut()) };
                if code < 0 {
                    return Err(hwaccel::decoder_error(codec_id, code, "avcodec_open2"));
                }
            }
            Ok(ctx)
        }

        pub fn decoder_error(&self, code: c_int, operation: &str) -> AvError {
            // SAFETY: self owns the initialized decoder.
            hwaccel::decoder_error(unsafe { (*self.ptr).codec_id }, code, operation)
        }

        pub fn as_mut_ptr(&mut self) -> *mut av::AVCodecContext {
            self.ptr
        }

        pub fn as_ptr(&self) -> *const av::AVCodecContext {
            self.ptr
        }
    }

    impl Drop for AvCodecCtx {
        fn drop(&mut self) {
            // SAFETY: единственный владелец контекста.
            unsafe { av::avcodec_free_context(&mut self.ptr) };
        }
    }

    /// `AVFrame` + `av_frame_free` (декодированные кадры, `av_frame_move_ref`).
    pub struct AvFrame {
        ptr: *mut av::AVFrame,
    }

    unsafe impl Send for AvFrame {}

    impl AvFrame {
        pub fn new() -> Self {
            // SAFETY: av_frame_alloc не имеет предусловий; NULL обрабатываем
            // panic'ом — исчерпание памяти на аллокации кадра фатально.
            let ptr = unsafe { av::av_frame_alloc() };
            assert!(!ptr.is_null(), "av_frame_alloc: нет памяти");
            Self { ptr }
        }

        pub fn as_mut_ptr(&mut self) -> *mut av::AVFrame {
            self.ptr
        }

        pub fn as_ptr(&self) -> *const av::AVFrame {
            self.ptr
        }

        /// Переместить ссылку из `src` в новый владелец
        /// (`av_frame_move_ref`: `src` остаётся чистым для reuse).
        ///
        /// # Safety
        /// `src` — валидный `*mut AVFrame` (заполненный или пустой).
        pub unsafe fn take_from(src: *mut av::AVFrame) -> Self {
            let mut dst = Self::new();
            unsafe { av::av_frame_move_ref(dst.as_mut_ptr(), src) };
            dst
        }

        /// Свежий выделенный кадр: указатель сбрасывается в NULL и
        /// перевыделяется (старый уничтожается).
        #[allow(dead_code)] // утилита RAII-обёртки
        pub fn reset(&mut self) {
            // SAFETY: единственный владелец.
            unsafe { av::av_frame_free(&mut self.ptr) };
            *self = Self::new();
        }

        /// Новый владелец, разделяющий буферы `src` (`av_frame_ref`,
        /// +1 к счётчику ссылок). Используется пулом аппаратного переноса:
        /// слот пула держит свою ссылку, потребитель — свою.
        ///
        /// # Safety
        /// `src` — валидный `*mut AVFrame`.
        pub unsafe fn ref_from(src: *mut av::AVFrame) -> Result<Self, AvError> {
            let mut dst = Self::new();
            // SAFETY: оба указателя валидны (контракт вызывающего).
            let code = unsafe { av::av_frame_ref(dst.as_mut_ptr(), src) };
            if code < 0 {
                return Err(AvError::new(code, "av_frame_ref"));
            }
            Ok(dst)
        }
    }

    impl Drop for AvFrame {
        fn drop(&mut self) {
            // SAFETY: единственный владелец.
            unsafe { av::av_frame_free(&mut self.ptr) };
        }
    }

    /// `AVPacket` + `av_packet_free` (владение передаётся между потоками
    /// через ограниченные очереди).
    pub struct AvPacket {
        ptr: *mut av::AVPacket,
    }

    unsafe impl Send for AvPacket {}

    impl AvPacket {
        pub fn new() -> Self {
            // SAFETY: av_packet_alloc не имеет предусловий.
            let ptr = unsafe { av::av_packet_alloc() };
            assert!(!ptr.is_null(), "av_packet_alloc: нет памяти");
            Self { ptr }
        }

        pub fn as_mut_ptr(&mut self) -> *mut av::AVPacket {
            self.ptr
        }

        pub fn as_ptr(&self) -> *const av::AVPacket {
            self.ptr
        }

        /// Забрать пакет: переместить ссылку из `self` в нового владельца
        /// (`av_packet_move_ref`); `self` остаётся пустым, но валидным для
        /// повторного `av_read_frame`.
        pub fn take(&mut self) -> Self {
            let mut dst = Self::new();
            // SAFETY: оба указателя — валидные AVPacket.
            unsafe { av::av_packet_move_ref(dst.as_mut_ptr(), self.as_mut_ptr()) };
            dst
        }
    }

    impl Drop for AvPacket {
        fn drop(&mut self) {
            // SAFETY: единственный владелец.
            unsafe { av::av_packet_free(&mut self.ptr) };
        }
    }

    /// `SwrContext` + `swr_free`: конверсия любого входного аудиоформата в
    /// interleaved stereo f32 на целевой частоте (даунмикс + ресемплинг).
    pub struct Swr {
        ptr: *mut av::SwrContext,
        input_layout: av::AVChannelLayout,
        input_format: av::AVSampleFormat,
        input_rate: c_int,
    }

    unsafe impl Send for Swr {}

    impl Swr {
        /// Стерео f32 на `out_rate` из конфигурации декодера.
        pub fn to_stereo_f32(
            in_layout: &av::AVChannelLayout,
            in_fmt: av::AVSampleFormat,
            in_rate: c_int,
            out_rate: c_int,
        ) -> Result<Self, AvError> {
            let mut out_layout: av::AVChannelLayout = unsafe { core::mem::zeroed() };
            // SAFETY: out_layout — валидный out-параметр (стерео-раскладка).
            unsafe { av::av_channel_layout_default(&mut out_layout, 2) };
            Self::to_f32(in_layout, in_fmt, in_rate, &out_layout, out_rate)
        }

        pub fn to_f32(
            in_layout: &av::AVChannelLayout,
            in_fmt: av::AVSampleFormat,
            in_rate: c_int,
            out_layout: &av::AVChannelLayout,
            out_rate: c_int,
        ) -> Result<Self, AvError> {
            let mut ptr: *mut av::SwrContext = core::ptr::null_mut();
            // SAFETY: все указатели/значения валидны; out — interleaved f32.
            let code = unsafe {
                av::swr_alloc_set_opts2(
                    &mut ptr,
                    out_layout,
                    av::AVSampleFormat::AV_SAMPLE_FMT_FLT,
                    out_rate,
                    in_layout,
                    in_fmt,
                    in_rate,
                    0,
                    core::ptr::null_mut(),
                )
            };
            if code < 0 {
                return Err(AvError::new(code, "swr_alloc_set_opts2"));
            }
            // SAFETY: ptr настроен выше.
            let code = unsafe { av::swr_init(ptr) };
            if code < 0 {
                unsafe { av::swr_free(&mut ptr) };
                return Err(AvError::new(code, "swr_init"));
            }
            let mut swr = Self {
                ptr,
                // SAFETY: zero initializes an empty destination for layout_copy.
                input_layout: unsafe { core::mem::zeroed() },
                input_format: in_fmt,
                input_rate: in_rate,
            };
            // SAFETY: retain a deep copy. The decoder may replace its layout
            // after negotiating the first frame or a mid-stream change.
            let code = unsafe { av::av_channel_layout_copy(&mut swr.input_layout, in_layout) };
            if code < 0 {
                return Err(AvError::new(code, "av_channel_layout_copy"));
            }
            Ok(swr)
        }

        /// swr_convert trusts the configured plane count and element width.
        /// Always check the actual frame before handing off extended_data.
        pub fn validate_input(&self, frame: &av::AVFrame) -> Result<(), AvError> {
            if frame.format != self.input_format as c_int
                || frame.sample_rate != self.input_rate
                || frame.ch_layout.nb_channels != self.input_layout.nb_channels
                // SAFETY: both layouts belong to live FFmpeg objects.
                || unsafe { av::av_channel_layout_compare(&frame.ch_layout, &self.input_layout) } != 0
                || frame.extended_data.is_null()
            {
                return Err(AvError::new(
                    -1,
                    "изменился формат PCM или расположение каналов",
                ));
            }
            Ok(())
        }

        pub fn as_mut_ptr(&mut self) -> *mut av::SwrContext {
            self.ptr
        }
    }

    impl Drop for Swr {
        fn drop(&mut self) {
            // SAFETY: единственный владелец.
            unsafe {
                av::swr_free(&mut self.ptr);
                av::av_channel_layout_uninit(&mut self.input_layout);
            }
        }
    }

    /// Копия `AVCodecParameters` (`avcodec_parameters_alloc/copy/free`).
    /// Позволяет видео-потоку переоткрыть декодер (откат HW -> SW) без доступа
    /// к `AVFormatContext` демультиплексора.
    pub struct AvCodecParams {
        ptr: *mut av::AVCodecParameters,
    }

    unsafe impl Send for AvCodecParams {}

    impl AvCodecParams {
        /// Копировать параметры из потока открытого контейнера.
        ///
        /// # Safety
        /// `src` — валидный `codecpar` потока открытого `AVFormatContext`.
        pub unsafe fn copy_from_stream(src: *const av::AVCodecParameters) -> Result<Self, AvError> {
            // SAFETY: avcodec_parameters_alloc не имеет предусловий.
            let ptr = unsafe { av::avcodec_parameters_alloc() };
            if ptr.is_null() {
                return Err(AvError::new(-1, "avcodec_parameters_alloc"));
            }
            // SAFETY: оба указателя валидны.
            let code = unsafe { av::avcodec_parameters_copy(ptr, src) };
            if code < 0 {
                let mut freed = ptr;
                // SAFETY: единственный владелец.
                unsafe { av::avcodec_parameters_free(&mut freed) };
                return Err(AvError::new(code, "avcodec_parameters_copy"));
            }
            Ok(Self { ptr })
        }

        pub fn as_mut_ptr(&mut self) -> *mut av::AVCodecParameters {
            self.ptr
        }
    }

    impl Drop for AvCodecParams {
        fn drop(&mut self) {
            // SAFETY: единственный владелец.
            unsafe { av::avcodec_parameters_free(&mut self.ptr) };
        }
    }

    /// Классификация результата `avcodec_receive_frame` для цикла декодера.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Receive {
        /// Кадр получен.
        Frame,
        /// Декодеру нужен вход (`AVERROR(EAGAIN)`).
        NeedInput,
        /// Конец потока после сброса (`AVERROR_EOF`).
        Eof,
        /// Неисправимая ошибка (код).
        Err(c_int),
    }

    /// `avcodec_receive_frame` -> [`Receive`].
    pub fn receive_frame(ctx: *mut av::AVCodecContext, frame: *mut av::AVFrame) -> Receive {
        // SAFETY: оба указателя валидны (контракт вызывающего).
        match unsafe { av::avcodec_receive_frame(ctx, frame) } {
            0 => Receive::Frame,
            code if code == AVERROR_EAGAIN => Receive::NeedInput,
            code if code == AVERROR_EOF => Receive::Eof,
            code => Receive::Err(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swr_rejects_changed_pcm_before_reading_planes() {
        use ffmpeg_sys_next as av;
        FfmpegRuntime::get().unwrap();
        let mut frame = ffi::AvFrame::new();
        // SAFETY: fresh exclusively owned frame. No conversion or read from
        // its planes takes place. The frame releases both native layouts.
        let f = unsafe { &mut *frame.as_mut_ptr() };
        let packed = av::AVSampleFormat::AV_SAMPLE_FMT_FLT;
        f.format = packed as i32;
        f.sample_rate = 48_000;
        unsafe { av::av_channel_layout_default(&mut f.ch_layout, 2) };
        let swr = ffi::Swr::to_stereo_f32(&f.ch_layout, packed, f.sample_rate, 48_000).unwrap();
        assert!(swr.validate_input(f).is_ok());
        f.format = av::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32;
        assert!(swr.validate_input(f).is_err());
        f.format = packed as i32;
        f.sample_rate = 44_100;
        assert!(swr.validate_input(f).is_err());
        f.sample_rate = 48_000;
        // Same channel count, different speaker mask (side left/right).
        unsafe {
            av::av_channel_layout_uninit(&mut f.ch_layout);
            assert_eq!(av::av_channel_layout_from_mask(&mut f.ch_layout, 0x600), 0);
        }
        assert_eq!(f.ch_layout.nb_channels, 2);
        assert!(swr.validate_input(f).is_err());
        unsafe {
            av::av_channel_layout_uninit(&mut f.ch_layout);
            av::av_channel_layout_default(&mut f.ch_layout, 1);
        }
        assert!(swr.validate_input(f).is_err());
    }

    /// Изображение и symphonia-аудио НЕ инициализируют FFmpeg (инвариант №2):
    /// до первого `FfmpegRuntime::get()` статическая ячейка пуста.
    #[test]
    fn lazy_init_only_on_get() {
        // Other tests use real AVFrames. Only a fresh process can assert the
        // initial state of this process-wide OnceLock regardless of test order.
        const CHILD: &str = "KOMA_TEST_FFMPEG_INIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_, module) = module_path!().split_once("::").expect("test module");
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", &format!("{module}::lazy_init_only_on_get")])
                .env(CHILD, "1")
                .status()
                .expect("isolated FFmpeg test");
            assert!(status.success());
            return;
        }
        assert!(FFMPEG.get().is_none(), "FFmpeg инициализирован до get()");
        let rt = FfmpegRuntime::get().expect("инициализация FFmpeg");
        // avformat_network_init на локальной системе успешен.
        assert!(rt.network_init_done);
        // Повторный вызов — тот же экземпляр, без повторной инициализации.
        assert!(core::ptr::eq(rt, FfmpegRuntime::get().unwrap()));
    }
}
