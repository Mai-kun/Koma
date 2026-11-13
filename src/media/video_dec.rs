//! Видео-конвейер FFmpeg: единый поток демультиплексирования, два декодера
//! (видео + аудио), ограниченные очереди и синхронизация по `serial`.
//!
//! Архитектура (инвариант AGENT.md №3 — UI/Render-поток не читает диск и не
//! декодирует):
//!
//! - **demux-поток** открывает файл через `libavformat` (строго после
//!   [`FfmpegRuntime::get`]), находит лучшие видео/аудио-потоки, создаёт
//!   декодеры и распределяет пакеты в две ограниченные очереди
//!   (`video_pkt_tx` / `audio_pkt_tx`) — файл открывается один раз;
//! - **видео-поток** декодирует пакеты (`libavcodec`) и кладёт готовые
//!   `AVFrame` (PTS в микросекундах) в очередь capacity 4 (`frame_tx`), с
//!   `serial` — номер поколения после seek (кадры устаревших поколений
//!   отбрасываются потребителем);
//! - **аудио-пакеты** декодируются в уже существующем потоке декодирования
//!   [`crate::player`] через [`ChannelAudioDecoder`] (тот же `AudioOutput` /
//!   `AudioClock` — audio-master синхронизация);
//! - обратное давление очередей: полный кадровый буфер останавливает видео-
//!   декодер, полные очереди пакетов — демультиплексор (естественный сон
//!   всех потоков на паузе).
//!
//! Seek: демультиплексор инкрементирует `serial` и перематывает контейнер;
//! декодеры сбрасываются по факту прихода пакета нового поколения (serial
//! монотонно растёт — гонок нет), потребители отбрасывают кадры старых
//! поколений.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender};
use ffmpeg_sys_next as av;

use crate::media::audio_dec::{AudioDecoder, AudioError, DecodeStatus};
use crate::media::ffmpeg_lazy::{self, ffi, AVERROR_EAGAIN, AVERROR_EOF, AV_NOPTS_VALUE};

/// Ёмкость очереди готовых видеокадров (кадры, ждущие показа).
const FRAME_QUEUE: usize = 4;
/// Ёмкость очереди видеопакетов (демультиплексирование вперёд).
const VIDEO_PKT_QUEUE: usize = 8;
/// Ёмкость очереди аудиопакетов (больше: пакеты аудио мельче).
const AUDIO_PKT_QUEUE: usize = 64;
/// Таймаут ожидания init-результата demux-потока (UI-поток ждёт синхронно).
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Таймаут опроса очереди аудиопакетов в [`ChannelAudioDecoder`].
const AUDIO_POLL: Duration = Duration::from_millis(50);

/// Метаданные видеопотока (для UI и рендера).
#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    /// Длительность контейнера, мкс (если известна).
    pub duration_us: Option<u64>,
    /// Частота кадров (avg_frame_rate, фолбэк r_frame_rate).
    pub fps: f64,
    /// Есть ли аудиопоток в контейнере.
    pub has_audio: bool,
    /// Поворот из метаданных (DISPLAYMATRIX), градусы.
    pub rotation_deg: f64,
    /// Sample Aspect Ratio (0 = квадратный пиксель).
    pub sar: f32,
}

/// Пакет с номером поколения: декодеры отбрасывают пакеты устаревших
/// поколений после seek.
pub struct OwnedPacket {
    pub serial: u64,
    pkt: ffi::AvPacket,
}

impl OwnedPacket {
    /// Переместить ссылку из `pkt` (для повторного чтения demux-потоком).
    pub fn from_pkt(serial: u64, pkt: &mut ffi::AvPacket) -> Self {
        Self { serial, pkt: pkt.take() }
    }

    /// # Safety
    /// Вызывающий гарантирует эксклюзивный доступ к пакету.
    pub unsafe fn as_mut_ptr(&mut self) -> *mut av::AVPacket {
        self.pkt.as_mut_ptr()
    }
}

/// Декодированный видеокадр с PTS в микросекундах и поколением.
pub struct VideoFrame {
    pub frame: ffi::AvFrame,
    /// PTS кадра относительно начала потока, мкс (audio-master время).
    pub pts_us: u64,
    pub serial: u64,
}

/// Сообщения очереди кадров: кадр или конец потока.
pub enum FrameMsg {
    Frame(VideoFrame),
    Eof,
}

/// Команды демультиплексору.
#[derive(Debug)]
pub enum DemuxCommand {
    /// Перемотка, мкс.
    Seek(u64),
    /// Остановить конвейер (потоки завершаются).
    Stop,
}

/// Инициализированные части аудиоконвейера (передаются в UI-поток после
/// открытия; декодер работает в существующем потоке `player`).
pub struct AudioStreamInit {
    pub pkt_rx: Receiver<Option<OwnedPacket>>,
    pub codec: ffi::AvCodecCtx,
    pub swr: ffi::Swr,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_us: Option<u64>,
}

/// Результат открытия сессии (передаётся demux-потоком в UI-поток).
struct SessionInit {
    video_join: JoinHandle<()>,
    info: VideoInfo,
    audio: Option<AudioStreamInit>,
}

/// Аудио-декодер из видео-контейнера: пакеты приходят из единого demux-потока
/// по каналу; декодирование выполняется в существующем потоке `player`
/// (тот же `AudioOutput`/`AudioClock`), реализуя трейт [`AudioDecoder`].
pub struct ChannelAudioDecoder {
    pkt_rx: Receiver<Option<OwnedPacket>>,
    codec: ffi::AvCodecCtx,
    swr: ffi::Swr,
    frame: ffi::AvFrame,
    sample_rate: u32,
    channels: u16,
    duration_us: Option<u64>,
    target_rate: u32,
    serial: Arc<AtomicU64>,
    my_serial: u64,
    /// Конец демультиплексированного потока (получен маркер EOF).
    src_eof: bool,
    /// Декодер сброшен (null-пакет отправлен) — после этого только Eof.
    eof_flushed: bool,
    /// Скратч: выход swr (interleaved stereo f32).
    scratch: Vec<f32>,
}

impl ChannelAudioDecoder {
    pub fn new(init: AudioStreamInit, target_rate: u32, serial: Arc<AtomicU64>) -> Self {
        let my_serial = serial.load(Ordering::Relaxed);
        Self {
            pkt_rx: init.pkt_rx,
            codec: init.codec,
            swr: init.swr,
            frame: ffi::AvFrame::new(),
            sample_rate: init.sample_rate,
            channels: init.channels,
            duration_us: init.duration_us,
            target_rate,
            serial,
            my_serial,
            src_eof: false,
            eof_flushed: false,
            scratch: Vec::new(),
        }
    }

    /// Конверсия кадра в stereo f32 на целевой частоте (как в
    /// `FfmpegAudioDecoder`).
    fn convert_frame(&mut self, out: &mut Vec<f32>) {
        // SAFETY: frame валиден (заполнен avcodec_receive_frame).
        let frame = unsafe { &*self.frame.as_ptr() };
        let n = frame.nb_samples;
        if n <= 0 {
            return;
        }
        let cap = (f64::from(n) * f64::from(self.target_rate) / f64::from(self.sample_rate.max(1)))
            .ceil() as usize
            + 64;
        self.scratch.clear();
        self.scratch.resize(cap * 2, 0.0);
        let out_ptr = self.scratch.as_mut_ptr() as *mut u8;
        let out_ptrs: [*mut u8; 1] = [out_ptr];
        // SAFETY: планы входного кадра валидны (nb_samples сэмплов).
        let converted = unsafe {
            av::swr_convert(
                self.swr.as_mut_ptr(),
                out_ptrs.as_ptr(),
                cap as i32,
                frame.extended_data as *const *const u8,
                n,
            )
        };
        if converted > 0 {
            out.extend_from_slice(&self.scratch[..converted as usize * 2]);
        }
    }

    /// Сброс декодера (null-пакет) и дренаж остатков swr.
    fn flush_and_drain(&mut self, out: &mut Vec<f32>) {
        // SAFETY: null-пакет = сигнал сброса декодера.
        let code = unsafe { av::avcodec_send_packet(self.codec.as_mut_ptr(), core::ptr::null()) };
        if code < 0 && code != AVERROR_EOF {
            tracing::warn!(target: "video", code, "ffmpeg: сброс аудиодекодера не удался");
        }
        let out_ptr = self.scratch.as_mut_ptr() as *mut u8;
        let out_ptrs: [*mut u8; 1] = [out_ptr];
        self.scratch.clear();
        self.scratch.resize(4096 * 2, 0.0);
        // SAFETY: null-вход = дренаж внутреннего буфера swr.
        let drained = unsafe {
            av::swr_convert(
                self.swr.as_mut_ptr(),
                out_ptrs.as_ptr(),
                4096,
                core::ptr::null(),
                0,
            )
        };
        if drained > 0 {
            out.extend_from_slice(&self.scratch[..drained as usize * 2]);
        }
        self.eof_flushed = true;
    }
}

impl AudioDecoder for ChannelAudioDecoder {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn duration_us(&self) -> Option<u64> {
        self.duration_us
    }

    fn decode_next_packet(&mut self, out_pcm: &mut Vec<f32>) -> Result<DecodeStatus, AudioError> {
        out_pcm.clear();
        loop {
            // Сначала выгребаем готовые кадры из декодера.
            match ffi::receive_frame(self.codec.as_mut_ptr(), self.frame.as_mut_ptr()) {
                ffi::Receive::Frame => {
                    self.convert_frame(out_pcm);
                    if !out_pcm.is_empty() {
                        return Ok(DecodeStatus::Progress);
                    }
                }
                ffi::Receive::NeedInput => {
                    if self.src_eof {
                        if self.eof_flushed {
                            return Ok(DecodeStatus::Eof);
                        }
                        self.flush_and_drain(out_pcm);
                        if !out_pcm.is_empty() {
                            return Ok(DecodeStatus::Progress);
                        }
                        continue;
                    }
                    match self.pkt_rx.recv_timeout(AUDIO_POLL) {
                        Ok(Some(mut owned)) => {
                            // Поколение: новый serial -> сброс декодера; старый
                            // -> пакет устарел (после seek).
                            let s = owned.serial;
                            if s > self.my_serial {
                                self.my_serial = s;
                                // SAFETY: эксклюзивный доступ к контексту.
                                unsafe { av::avcodec_flush_buffers(self.codec.as_mut_ptr()) };
                            } else if s < self.my_serial {
                                continue;
                            }
                            // SAFETY: контекст и пакет валидны.
                            let code = unsafe {
                                av::avcodec_send_packet(self.codec.as_mut_ptr(), owned.as_mut_ptr())
                            };
                            if code < 0 && code != AVERROR_EAGAIN {
                                tracing::warn!(
                                    target: "video",
                                    code,
                                    "ffmpeg: аудиопакет пропущен (send_packet)"
                                );
                            }
                        }
                        Ok(None) => {
                            self.src_eof = true;
                        }
                        // Нет пакетов — пустой Progress: поток декодирования
                        // заснёт на 2 мс и повторит (см. player::decode_worker).
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            return Ok(DecodeStatus::Progress)
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            return Ok(DecodeStatus::Eof)
                        }
                    }
                }
                ffi::Receive::Eof => return Ok(DecodeStatus::Eof),
                ffi::Receive::Err(code) => {
                    tracing::warn!(target: "video", code, "ffmpeg: аудиокадр пропущен (receive_frame)");
                }
            }
        }
    }

    fn seek(&mut self, _pos_us: u64) -> Result<(), AudioError> {
        // Саму перемотку выполняет demux-поток (единая позиция файла); здесь
        // только сбрасываем состояние — новые пакеты придут с новым serial.
        // SAFETY: эксклюзивный доступ к контексту.
        unsafe { av::avcodec_flush_buffers(self.codec.as_mut_ptr()) };
        self.src_eof = false;
        self.eof_flushed = false;
        Ok(())
    }

    fn extract_cover_art(&mut self) -> Option<Vec<u8>> {
        // Видео-контейнер: обложка не извлекается (не применяется).
        None
    }
}

/// Видеосессия: хэндл UI-потока над демультиплексором и декодерами.
pub struct VideoSession {
    ctrl_tx: Sender<DemuxCommand>,
    /// Очередь готовых кадров (потребитель — VideoPass в UI-потоке).
    pub frame_rx: Receiver<FrameMsg>,
    /// Счётчик поколений (потребитель отбрасывает кадры старых поколений).
    pub serial: Arc<AtomicU64>,
    /// Флаг конца видео (кадровое поколение EOF, ставится видео-потоком).
    pub eof: Arc<AtomicBool>,
    /// Флаг остановки сессии: видео-поток проверяет его при забитом кадровом
    /// буфере (иначе Drop с join повис бы на заблокированной отправке).
    quit: Arc<AtomicBool>,
    pub info: VideoInfo,
    /// Аудио-декодер (None — видео без звуковой дорожки).
    pub audio_decoder: Option<ChannelAudioDecoder>,
    threads: Vec<JoinHandle<()>>,
}

impl VideoSession {
    /// Открыть файл и запустить конвейер (demux + видео-потоки). Блокирует
    /// UI-поток до готовности demux (локальные файлы — десятки мс).
    pub fn open(path: &Path, output_rate: u32) -> anyhow::Result<Self> {
        // Инвариант №2: инициализация FFmpeg строго здесь.
        ffmpeg_lazy::FfmpegRuntime::get().map_err(|e| anyhow::anyhow!("ffmpeg: {e}"))?;

        let (ctrl_tx, ctrl_rx) = bounded::<DemuxCommand>(16);
        let (ready_tx, ready_rx) = bounded::<Result<SessionInit, String>>(1);
        let (frame_tx, frame_rx) = bounded::<FrameMsg>(FRAME_QUEUE);
        let (video_pkt_tx, video_pkt_rx) = bounded::<Option<OwnedPacket>>(VIDEO_PKT_QUEUE);
        let (audio_pkt_tx, audio_pkt_rx) = bounded::<Option<OwnedPacket>>(AUDIO_PKT_QUEUE);
        let serial = Arc::new(AtomicU64::new(0));
        let eof = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));

        let demux_path = path.to_path_buf();
        let demux_join = {
            let serial = Arc::clone(&serial);
            let eof = Arc::clone(&eof);
            let quit = Arc::clone(&quit);
            std::thread::Builder::new()
                .name("video-demux".into())
                .spawn(move || {
                    demux_thread(
                        &demux_path,
                        output_rate,
                        ctrl_rx,
                        ready_tx,
                        frame_tx,
                        video_pkt_tx,
                        video_pkt_rx,
                        audio_pkt_tx,
                        audio_pkt_rx,
                        serial,
                        eof,
                        quit,
                    )
                })?
        };

        // Ожидание открытия файла (UI-поток блокируется — локальные файлы
        // открываются быстро; сетевые протоколы сознательно не в приоритете).
        let init = ready_rx
            .recv_timeout(OPEN_TIMEOUT)
            .map_err(|_| anyhow::anyhow!("demux-поток не ответил (таймаут {OPEN_TIMEOUT:?})"))?
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let mut threads = vec![demux_join, init.video_join];
        threads.retain(|h| !h.is_finished());
        let audio_decoder = init
            .audio
            .map(|a| ChannelAudioDecoder::new(a, output_rate, Arc::clone(&serial)));

        tracing::info!(
            target: "video",
            path = %path.display(),
            width = init.info.width,
            height = init.info.height,
            fps = format!("{:.3}", init.info.fps),
            has_audio = init.info.has_audio,
            rotation = format!("{:.1}", init.info.rotation_deg),
            "видео-конвейер запущен"
        );

        Ok(Self {
            ctrl_tx,
            frame_rx,
            serial,
            eof,
            quit,
            info: init.info,
            audio_decoder,
            threads,
        })
    }

    /// Перемотка: инкремент поколения + seek демультиплексора.
    pub fn seek(&self, pos_us: u64) {
        let _ = self.ctrl_tx.send(DemuxCommand::Seek(pos_us));
    }

    /// Конец видео-потока (для авто-переключения трека, если нет аудио).
    pub fn is_ended(&self) -> bool {
        self.eof.load(Ordering::Relaxed)
    }
}

impl Drop for VideoSession {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        let _ = self.ctrl_tx.send(DemuxCommand::Stop);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
        tracing::debug!(target: "video", "видео-конвейер остановлен");
    }
}

/// Видеопоток: декодирование пакетов в кадры и публикация в очередь
/// (capacity 4 — обратное давление на demux-поток).
#[allow(clippy::too_many_arguments)]
fn video_thread(
    mut codec: ffi::AvCodecCtx,
    pkt_rx: Receiver<Option<OwnedPacket>>,
    frame_tx: Sender<FrameMsg>,
    serial: Arc<AtomicU64>,
    eof: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    time_base: av::AVRational,
    base_us: i64,
) {
    let mut frame = ffi::AvFrame::new();
    let mut my_serial = serial.load(Ordering::Relaxed);
    let mut eof_sent = false;

    loop {
        match pkt_rx.recv() {
            Ok(Some(mut owned)) => {
                eof_sent = false;
                let s = owned.serial;
                if s > my_serial {
                    // Новое поколение: сброс декодера (после seek).
                    my_serial = s;
                    // SAFETY: эксклюзивный доступ к контексту.
                    unsafe { av::avcodec_flush_buffers(codec.as_mut_ptr()) };
                } else if s < my_serial {
                    continue; // устаревший пакет
                }
                // SAFETY: контекст и пакет валидны.
                let code = unsafe {
                    av::avcodec_send_packet(codec.as_mut_ptr(), owned.as_mut_ptr())
                };
                if code < 0 && code != AVERROR_EAGAIN {
                    tracing::warn!(target: "video", code, "ffmpeg: видеопакет пропущен (send_packet)");
                }
                // Выгребаем все готовые кадры.
                loop {
                    match ffi::receive_frame(codec.as_mut_ptr(), frame.as_mut_ptr()) {
                        ffi::Receive::Frame => {
                            // SAFETY: перемещение заполненного кадра.
                            let owned_frame =
                                unsafe { ffi::AvFrame::take_from(frame.as_mut_ptr()) };
                            // PTS: best_effort_timestamp (фолбэк pts) в
                            // pkt_timebase, нормализация на старт потока.
                            // SAFETY: чтение полей валидного кадра.
                            let pts_us = unsafe {
                                let f = &*owned_frame.as_ptr();
                                let p = if f.best_effort_timestamp != AV_NOPTS_VALUE
                                    && f.best_effort_timestamp >= 0
                                {
                                    f.best_effort_timestamp
                                } else if f.pts > 0 {
                                    f.pts
                                } else {
                                    0
                                };
                                let us = av::av_rescale_q(
                                    p,
                                    time_base,
                                    av::AVRational { num: 1, den: 1_000_000 },
                                );
                                (us - base_us).max(0) as u64
                            };
                            let msg = FrameMsg::Frame(VideoFrame {
                                frame: owned_frame,
                                pts_us,
                                serial: my_serial,
                            });
                            if !send_frame(&frame_tx, msg, &quit) {
                                return; // потребитель ушёл или сессия остановлена
                            }
                        }
                        ffi::Receive::NeedInput | ffi::Receive::Eof => break,
                        ffi::Receive::Err(code) => {
                            tracing::warn!(target: "video", code, "ffmpeg: видеокадр пропущен (receive_frame)");
                            break;
                        }
                    }
                }
            }
            Ok(None) => {
                // Маркер конца потока: сброс декодера и дренаж кадров.
                if !eof_sent {
                    eof_sent = true;
                    // SAFETY: null-пакет = сброс декодера.
                    let code =
                        unsafe { av::avcodec_send_packet(codec.as_mut_ptr(), core::ptr::null()) };
                    if code < 0 && code != AVERROR_EOF {
                        tracing::warn!(target: "video", code, "ffmpeg: сброс видеодекодера (EOF)");
                    }
                    while let ffi::Receive::Frame = ffi::receive_frame(codec.as_mut_ptr(), frame.as_mut_ptr()) {
                        // SAFETY: перемещение заполненного кадра.
                        let owned_frame = unsafe { ffi::AvFrame::take_from(frame.as_mut_ptr()) };
                        // SAFETY: чтение полей валидного кадра.
                        let pts_us = unsafe {
                            let f = &*owned_frame.as_ptr();
                            let p = if f.best_effort_timestamp > 0 {
                                f.best_effort_timestamp
                            } else {
                                f.pts.max(0)
                            };
                            let us = av::av_rescale_q(
                                p,
                                time_base,
                                av::AVRational { num: 1, den: 1_000_000 },
                            );
                            (us - base_us).max(0) as u64
                        };
                        let msg = FrameMsg::Frame(VideoFrame {
                            frame: owned_frame,
                            pts_us,
                            serial: my_serial,
                        });
                        if !send_frame(&frame_tx, msg, &quit) {
                            return;
                        }
                    }
                    eof.store(true, Ordering::Relaxed);
                    let _ = frame_tx.send(FrameMsg::Eof);
                }
            }
            Err(crossbeam_channel::RecvError) => return, // конвейер остановлен
        }
    }
}

/// Отправка кадра в очередь с ожиданием места, но без вечной блокировки:
/// при остановке сессии (`quit`) или уходе потребителя — отказ. Возвращает
/// `true`, если кадр отправлен.
fn send_frame(
    frame_tx: &Sender<FrameMsg>,
    msg: FrameMsg,
    quit: &std::sync::atomic::AtomicBool,
) -> bool {
    let mut msg = Some(msg);
    loop {
        match frame_tx.try_send(msg.take().expect("сообщение кадра не потреблено")) {
            Ok(()) => return true,
            Err(crossbeam_channel::TrySendError::Full(m)) => {
                msg = Some(m);
                if quit.load(Ordering::Relaxed) {
                    return false;
                }
                std::thread::park_timeout(Duration::from_millis(2));
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// Поток демультиплексирования: открытие файла, поиск потоков, создание
/// декодеров и распределение пакетов по двум ограниченным очередям.
#[allow(clippy::too_many_arguments)]
fn demux_thread(
    path: &Path,
    output_rate: u32,
    ctrl_rx: Receiver<DemuxCommand>,
    ready_tx: Sender<Result<SessionInit, String>>,
    frame_tx: Sender<FrameMsg>,
    video_pkt_tx: Sender<Option<OwnedPacket>>,
    video_pkt_rx: Receiver<Option<OwnedPacket>>,
    audio_pkt_tx: Sender<Option<OwnedPacket>>,
    audio_pkt_rx: Receiver<Option<OwnedPacket>>,
    serial: Arc<AtomicU64>,
    eof: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
) {
    // ---- Открытие: строго в этом потоке (UI-поток не читает диск) ----
    let opened = (|| -> Result<(ffi::AvFormat, ffi::AvCodecCtx, SessionParts), String> {
        let mut fmt = ffi::AvFormat::open(path).map_err(|e| e.to_string())?;
        let video_index = fmt
            .best_stream(av::AVMediaType::AVMEDIA_TYPE_VIDEO)
            .map_err(|e| e.to_string())?;
        let audio_index = fmt
            .best_stream(av::AVMediaType::AVMEDIA_TYPE_AUDIO)
            .ok();

        // SAFETY: индексы получены av_find_best_stream (валидны).
        let video_stream = unsafe { fmt.stream(video_index) };
        let (time_base, start_time, fps, sar, rotation) = unsafe {
            let tb = (*video_stream).time_base;
            let st = (*video_stream).start_time;
            // SAFETY: чтение полей (av_guess_frame_rate не меняет контекст).
            let fr = av::av_guess_frame_rate(fmt.as_mut_ptr(), video_stream, core::ptr::null_mut());
            let par = (*video_stream).codecpar;
            let sar = if (*video_stream).sample_aspect_ratio.num > 0 {
                (*video_stream).sample_aspect_ratio
            } else {
                (*par).sample_aspect_ratio
            };
            // Поворот: DISPLAYMATRIX в side data параметров кодека.
            let sd = av::av_packet_side_data_get(
                (*par).coded_side_data,
                (*par).nb_coded_side_data,
                av::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
            );
            let rotation = if !sd.is_null() && !(*sd).data.is_null() {
                av::av_display_rotation_get((*sd).data as *const i32)
            } else {
                0.0
            };
            (tb, st, fr, sar, rotation)
        };

        let mut video_codec = ffi::AvCodecCtx::open_decoder(video_stream).map_err(|e| e.to_string())?;
        // PTS кадров считаем в time_base потока (pkt_timebase).
        // SAFETY: эксклюзивный доступ к контексту.
        unsafe { (*video_codec.as_mut_ptr()).pkt_timebase = time_base };

        // Аудиодекодер + swr -> stereo f32 на частоте устройства.
        let audio: Option<AudioStreamInit> = match audio_index {
            Some(ai) => Some({
                // SAFETY: индекс валиден.
                let (codec, sample_rate, channels, sample_fmt, layout) = unsafe {
                    let stream = fmt.stream(ai);
                    let codec = ffi::AvCodecCtx::open_decoder(stream).map_err(|e| e.to_string())?;
                    let c = &*codec.as_ptr();
                    (
                        codec,
                        c.sample_rate,
                        c.ch_layout.nb_channels,
                        c.sample_fmt,
                        &c.ch_layout as *const av::AVChannelLayout,
                    )
                };
                let swr = ffi::Swr::to_stereo_f32(
                    layout,
                    sample_fmt,
                    sample_rate,
                    output_rate as i32,
                )
                .map_err(|e| e.to_string())?;
                AudioStreamInit {
                    pkt_rx: audio_pkt_rx,
                    codec,
                    swr,
                    sample_rate: u32::try_from(sample_rate).unwrap_or(output_rate),
                    channels: u16::try_from(channels).unwrap_or(2),
                    duration_us: fmt.duration_us(),
                }
            }),
            None => None,
        };

        // Метаданные для UI/рендера.
        // SAFETY: video_index валиден.
        let (width, height) = unsafe {
            let par = (*fmt.stream(video_index)).codecpar;
            ((*par).width, (*par).height)
        };
        let info = VideoInfo {
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
            duration_us: fmt.duration_us(),
            fps: if fps.num > 0 && fps.den > 0 {
                f64::from(fps.num) / f64::from(fps.den)
            } else {
                0.0
            },
            has_audio: audio_index.is_some(),
            rotation_deg: rotation,
            sar: if sar.num > 0 && sar.den > 0 {
                sar.num as f32 / sar.den as f32
            } else {
                0.0
            },
        };
        // Нормализация PTS: вычитаем время старта видеопотока.
        let base_us = if start_time > 0 {
            // SAFETY: чистая арифметика libavutil.
            unsafe {
                av::av_rescale_q(start_time, time_base, av::AVRational { num: 1, den: 1_000_000 })
            }
        } else {
            0
        };

        Ok((
            fmt,
            video_codec,
            SessionParts { video_index, audio_index, time_base, base_us, info, audio },
        ))
    })();

    let (mut fmt, video_codec, parts) = match opened {
        Ok(x) => x,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    // Видео-поток декодирования.
    let video_join = match std::thread::Builder::new()
        .name("video-decode".into())
        .spawn({
            let frame_tx = frame_tx.clone();
            let serial = Arc::clone(&serial);
            let eof = Arc::clone(&eof);
            let quit = Arc::clone(&quit);
            move || {
                video_thread(
                    video_codec,
                    video_pkt_rx,
                    frame_tx,
                    serial,
                    eof,
                    quit,
                    parts.time_base,
                    parts.base_us,
                )
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("не удалось запустить видео-поток: {e}")));
            return;
        }
    };

    // Ответ UI-потоку: метаданные + аудио-части (pkt_rx уже внутри).
    let audio = parts.audio;
    let info = parts.info.clone();
    let _ = ready_tx.send(Ok(SessionInit { video_join, info, audio }));

    // ---- Цикл демультиплексирования ----
    let mut pkt = ffi::AvPacket::new();
    let mut fmt_eof = false; // маркер EOF уже отправлен декодерам
    let mut quit = false;

    loop {
        // Команды UI-потока.
        loop {
            match ctrl_rx.try_recv() {
                Ok(DemuxCommand::Seek(us)) => {
                    serial.fetch_add(1, Ordering::Relaxed);
                    eof.store(false, Ordering::Relaxed);
                    fmt_eof = false;
                    // Seek по видеопотоку (BACKWARD — до ключевого кадра).
                    // SAFETY: контекст/индексы валидны.
                    unsafe {
                        let stream = fmt.stream(parts.video_index);
                        let ts = av::av_rescale_q(
                            us as i64,
                            av::AVRational { num: 1, den: 1_000_000 },
                            (*stream).time_base,
                        );
                        let code = av::av_seek_frame(
                            fmt.as_mut_ptr(),
                            parts.video_index as i32,
                            ts,
                            av::AVSEEK_FLAG_BACKWARD,
                        );
                        if code < 0 {
                            // Фолбэк: seek в единицах AV_TIME_BASE (мкс).
                            let _ = av::av_seek_frame(
                                fmt.as_mut_ptr(),
                                -1,
                                us as i64,
                                av::AVSEEK_FLAG_BACKWARD,
                            );
                        }
                    }
                    tracing::debug!(target: "video", pos_us = us, "demux: перемотка");
                }
                Ok(DemuxCommand::Stop) => {
                    quit = true;
                    break;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    quit = true;
                    break;
                }
            }
        }
        if quit {
            break;
        }

        if fmt_eof {
            // EOF уже отправлен: ждём команд (seek возобновляет чтение).
            std::thread::park_timeout(Duration::from_millis(10));
            continue;
        }

        // SAFETY: чтение в пустой пакет.
        let code = unsafe { av::av_read_frame(fmt.as_mut_ptr(), pkt.as_mut_ptr()) };
        if code < 0 {
            if code != AVERROR_EOF {
                tracing::warn!(target: "video", code, "demux: av_read_frame (остановка потока)");
            }
            // Конец файла: маркер EOF декодерам и флаг конца видео (ставит
            // demux-поток — не зависит от дренирования кадровой очереди
            // рендером, который может быть приостановлен композитором).
            send_eof_marker(&video_pkt_tx, &ctrl_rx);
            send_eof_marker(&audio_pkt_tx, &ctrl_rx);
            eof.store(true, Ordering::Relaxed);
            fmt_eof = true;
            continue;
        }

        // Маршрутизация пакета выбранным потокам (прочие — субтитры,
        // обложки — сбрасываются).
        // SAFETY: чтение индекса валидного пакета.
        let idx = unsafe { (*pkt.as_mut_ptr()).stream_index } as usize;
        if idx == parts.video_index {
            route_packet(&video_pkt_tx, serial.load(Ordering::Relaxed), &mut pkt, &ctrl_rx);
        } else if Some(idx) == parts.audio_index {
            route_packet(&audio_pkt_tx, serial.load(Ordering::Relaxed), &mut pkt, &ctrl_rx);
        }
        // SAFETY: пакет больше никому не передан (take) либо не нужен.
        unsafe { av::av_packet_unref(pkt.as_mut_ptr()) };
    }
}

/// Отправка маркера EOF в очередь пакетов: ждём места (маркер терять нельзя),
/// команды Stop проверяются между попытками.
fn send_eof_marker(tx: &Sender<Option<OwnedPacket>>, ctrl_rx: &Receiver<DemuxCommand>) {
    loop {
        match tx.try_send(None) {
            Ok(()) => return,
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                if let Ok(DemuxCommand::Stop) = ctrl_rx.try_recv() {
                    return;
                }
                std::thread::park_timeout(Duration::from_millis(2));
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
        }
    }
}

/// Отправка пакета в очередь с ожиданием места без вечной блокировки:
/// `try_send` + короткий сон; команды проверяются между попытками (seek
/// должен дойти до декодеров даже при переполненных очередях).
fn route_packet(
    tx: &Sender<Option<OwnedPacket>>,
    serial: u64,
    pkt: &mut ffi::AvPacket,
    ctrl_rx: &Receiver<DemuxCommand>,
) {
    let mut owned = OwnedPacket::from_pkt(serial, pkt);
    loop {
        match tx.try_send(Some(owned)) {
            Ok(()) => return,
            Err(crossbeam_channel::TrySendError::Full(p)) => {
                match p {
                    Some(o) => owned = o,
                    None => return, // не отправляем маркер EOF повторно
                }
                if let Ok(DemuxCommand::Stop) = ctrl_rx.try_recv() {
                    return; // пакет теряется — конвейер останавливается
                }
                std::thread::park_timeout(Duration::from_millis(2));
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
        }
    }
}

/// Части, вычисленные при открытии (внутренние).
struct SessionParts {
    video_index: usize,
    audio_index: Option<usize>,
    time_base: av::AVRational,
    base_us: i64,
    info: VideoInfo,
    audio: Option<AudioStreamInit>,
}
