//! Видео-конвейер FFmpeg: единый поток демультиплексирования, два декодера
//! (видео + аудио), ограниченные очереди и синхронизация по `serial`.
//!
//! Архитектура (инвариант AGENT.md №3 — UI/Render-поток не читает диск и не
//! декодирует):
//!
//! - **demux-поток** открывает файл через `libavformat` (строго после
//!   [`FfmpegRuntime::get`]), находит лучшие видео/аудио-потоки (или
//!   выбранные в настройках дорожки), создаёт декодеры и распределяет пакеты
//!   в две ограниченные очереди (`video_pkt_tx` / `audio_pkt_tx`) — файл
//!   открывается один раз. Здесь же (эпизодический лёгкий труд) декодируются
//!   субтитры выбранной дорожки (`avcodec_decode_subtitle2` -> строки
//!   `Dialogue:` в канал [`SubEvent`] для libass), извлекаются вшитые шрифты
//!   (attachments `AV_CODEC_ID_TTF/OTF`) и загружаются внешние субтитры
//!   (`.ass`/`.ssa`/`.srt` рядом с видеофайлом);
//! - **видео-поток** декодирует пакеты (`libavcodec`) и кладёт готовые
//!   `AVFrame` (PTS в микросекундах) в очередь capacity 8 (`frame_tx`), с
//!   `serial` — номер поколения после seek (кадры устаревших поколений
//!   отбрасываются потребителем). Аппаратные кадры (VAAPI/D3D11VA) переносятся
//!   `av_hwframe_transfer_data` в системную NV12/P010 через пул переиспользуе-
//!   мых буферов ([`hwaccel::HwFramePool`]); устойчивые сбои hw-декодера
//!   вызывают бесшовный откат на программное декодирование (переоткрытие из
//!   копии параметров потока);
//! - **аудио-пакеты** декодируются в уже существующем потоке декодирования
//!   [`crate::player`] через [`ChannelAudioDecoder`] (тот же `AudioOutput` /
//!   `AudioClock` — audio-master синхронизация);
//! - обратное давление очередей: полный кадровый буфер останавливает видео-
//!   декодер, полные очереди пакетов — демультиплексор (естественный сон
//!   всех потоков на паузе).
//!
//! Seek: UI инкрементирует `serial`, demux перематывает контейнер;
//! декодеры сбрасываются по факту прихода пакета нового поколения (serial
//! монотонно растёт — гонок нет), потребители отбрасывают кадры старых
//! поколений. События встроенных субтитров также несут номер поколения.

use core::ffi::{CStr, c_char, c_int};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use ffmpeg_sys_next as av;

use crate::media::audio_dec::{AudioDecoder, AudioError, DecodeStatus};
use crate::media::ffmpeg_lazy::{self, AV_NOPTS_VALUE, AVERROR_EAGAIN, AVERROR_EOF, ffi};
use crate::media::hwaccel;
use crate::media::subtitles::{self, srt_to_ass_dialogue};

/// Ёмкость очереди готовых видеокадров (кадры, ждущие показа). 8 кадров
/// (~133 мс @60 fps) сглаживают короткие задержки декодирования без роста
/// пула системных кадров (тот растёт лениво под максимум живых кадров).
const FRAME_QUEUE: usize = 8;
/// Ёмкость очереди видеопакетов (демультиплексирование вперёд). Запас
/// ~4-8 с потока: крупные интерлив-пачки одного типа в MP4/MKV и короткие
/// задержки чтения с диска (холодный page cache) не должны блокировать
/// demux-поток и осушать показ. Худший случай по памяти: 4K HEVC
/// (~200 КБ/пакет) ≈ 51 МБ.
const VIDEO_PKT_QUEUE: usize = 256;
/// Ёмкость staging-буфера demux для видеопакетов при полном канале. Развязка
/// двух каналов: полная видеоочередь не блокирует чтение файла (и подачу
/// аудио — иначе часы замирают, видео «фризит»); ожидание видео начинается
/// только когда полны И канал, И staging (суммарно ~512 пакетов ≈ 8 с).
const VIDEO_STAGING_QUEUE: usize = 256;
/// Ёмкость очереди аудиопакетов: AAC ≈ 21 мс/пакет → запас ~5 с; пакеты
/// мелкие, память несущественна. Пока demux заблокирован на полной
/// видео-очереди, звук обязан продолжать поступать в декодер.
const AUDIO_PKT_QUEUE: usize = 256;

// A paused seek can need two seconds of audio before its video frame.
// Reserve another second for interleaving and decoder reorder. Opus can
// change packet duration midstream, down to 2.5 ms. Never trust reported
// frame sizes to allocate an unbounded channel.
fn audio_packet_capacity(
    codec: av::AVCodecID,
    rate: i32,
    samples: i32,
    system_video: bool,
) -> usize {
    // At 24 fps a synchronous system transform may buffer over 30 inputs
    // before yielding a picture. A paused audio consumer cannot help demux
    // reach that picture. Budget two extra seconds only for this backend.
    let seconds = if system_video { 5usize } else { 3 };
    let max_packets = seconds * 400; // Opus minimum packet is 2.5 ms
    if codec == av::AVCodecID::AV_CODEC_ID_OPUS {
        return max_packets;
    }
    if rate <= 0 || samples <= 0 {
        return AUDIO_PKT_QUEUE;
    }
    (rate as usize)
        .saturating_mul(seconds)
        .div_ceil(samples as usize)
        .clamp(AUDIO_PKT_QUEUE, max_packets)
}

/// Ёмкость очереди субтитровых событий (переполнение = дроп событий).
const SUB_EVENT_QUEUE: usize = 256;
/// Таймаут ожидания init-результата demux-потока (UI-поток ждёт синхронно).
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Таймаут опроса очереди аудиопакетов в [`ChannelAudioDecoder`].
const AUDIO_POLL: Duration = Duration::from_millis(20);
const AV_US: av::AVRational = av::AVRational {
    num: 1,
    den: 1_000_000,
};

#[derive(Debug, Clone)]
pub struct Chapter {
    pub title: String,
    pub start_us: u64,
    pub end_us: Option<u64>,
}

fn chapter_time(ticks: i64, base: av::AVRational, origin: i64) -> Option<i64> {
    if ticks == AV_NOPTS_VALUE || base.num <= 0 || base.den <= 0 {
        return None;
    }
    let micros = i128::from(ticks) * i128::from(base.num) * 1_000_000 / i128::from(base.den);
    i64::try_from(micros - i128::from(origin)).ok()
}

fn normalize_chapters(chapters: &mut Vec<Chapter>, duration: Option<u64>) {
    if let Some(duration) = duration.filter(|&d| d > 0) {
        chapters.retain(|c| c.start_us < duration);
        for c in chapters.iter_mut() {
            c.end_us = c.end_us.map(|e| e.min(duration));
        }
    }
    chapters.sort_by_key(|c| c.start_us);
    chapters.dedup_by_key(|c| c.start_us);
    for c in chapters {
        c.end_us = c.end_us.filter(|&end| end > c.start_us);
    }
}

fn read_chapters(fmt: &ffi::AvFormat, origin: i64) -> Arc<[Chapter]> {
    // SAFETY: demux owns this context until all chapter values have been copied.
    let ctx = unsafe { &*fmt.as_ptr() };
    let mut out = Vec::new();
    if !ctx.chapters.is_null() {
        for i in 0..ctx.nb_chapters.min(4096) as usize {
            // SAFETY: the array has nb_chapters slots. Ignore null entries.
            let Some(ch) = (unsafe { (*ctx.chapters.add(i)).as_ref() }) else {
                continue;
            };
            let Some(start) = chapter_time(ch.start, ch.time_base, origin) else {
                continue;
            };
            let end = chapter_time(ch.end, ch.time_base, origin);
            if start < 0 && end.is_none_or(|e| e <= 0) {
                continue;
            }
            // SAFETY: metadata belongs to the same live chapter.
            let title = unsafe { dict_str(ch.metadata, b"title\0") }.unwrap_or_default();
            out.push(Chapter {
                title: title
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(160)
                    .collect(),
                start_us: start.max(0) as u64,
                end_us: end.and_then(|e| u64::try_from(e).ok()),
            });
        }
    }
    normalize_chapters(&mut out, fmt.duration_us());
    out.into()
}

#[test]
fn chapter_times_share_origin_and_ignore_bad_tables() {
    let ms = av::AVRational { num: 1, den: 1000 };
    assert_eq!(chapter_time(2300, ms, 300_000), Some(2_000_000));
    assert_eq!(chapter_time(-100, ms, -500_000), Some(400_000));
    assert_eq!(chapter_time(0, av::AVRational { num: 1, den: 0 }, 0), None);
    assert_eq!(chapter_time(AV_NOPTS_VALUE, ms, 0), None);
    let mut chapters: Vec<_> = [(8, 22), (3, 2), (20, 21), (3, 9)]
        .into_iter()
        .map(|(start_us, end)| Chapter {
            start_us,
            end_us: Some(end),
            title: String::new(),
        })
        .collect();
    normalize_chapters(&mut chapters, Some(20));
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0].start_us, 3);
    assert_eq!(chapters[0].end_us, None);
    assert_eq!(chapters[1].end_us, Some(20));
}

/// Метаданные видеопотока (для UI и рендера).
#[derive(Debug, Clone)]
pub struct VideoInfo {
    /// Absolute container index and the signed origin used by demux_thread.
    pub video_index: usize,
    pub origin_us: i64,
    pub source_version: Option<crate::files::FileVersion>,
    pub external_names: Vec<String>,
    pub external_name: Option<String>,
    pub chapters: Arc<[Chapter]>,
    pub width: u32,
    pub height: u32,
    /// Длительность контейнера, мкс (если известна).
    pub duration_us: Option<u64>,
    /// Оценка FFmpeg (av_guess_frame_rate).
    pub fps: f64,
    /// Есть ли аудиопоток в контейнере.
    pub has_audio: bool,
    pub audio_index: Option<usize>,
    pub sub_index: Option<usize>,
    /// Поворот из метаданных (DISPLAYMATRIX), градусы.
    pub rotation_deg: f64,
    /// Sample Aspect Ratio (0 = квадратный пиксель).
    pub sar: f32,
    /// Настроено ли устройство при открытии. Фактический режим после
    /// получения кадра — [`VideoSession::hw_flag`].
    pub hw_active: bool,
    /// Validated Media Foundation decoder with CPU output, no D3D11VA transfer.
    pub system_decoder: bool,
    /// Имя контейнера (AVInputFormat.name, «mov,mp4,m4a,…»).
    pub container: String,
    /// Имя видеокодека (avcodec_get_name).
    pub vcodec: String,
    /// Профиль кодека (avcodec_profile_name, например «High 4:4:4
    /// Predictive»); пусто — FFmpeg не знает профиль.
    pub profile: String,
    /// Уровень кодека (целый AVCodecContext.level, например 40 = Level 4.0).
    pub level: u32,
    /// Глубина цвета первого компонента пиксельного формата (8/10/12/16).
    pub bit_depth: u32,
    /// Статус HDR-метаданных потока: «Mastering + CLL», «Mastering», «CLL»,
    /// «нет» (side data codecpar'а на момент открытия).
    pub hdr_meta: String,
    /// Имя пиксельного формата потока (av_get_pix_fmt_name).
    pub pix_fmt: String,
    /// Общий битрейт контейнера, бит/с (если указан).
    pub bitrate_bps: Option<u64>,
    pub file_bytes: Option<u64>,
    pub hw_requested: bool,
    /// Stream tags, independent of renderer fallbacks and transferred surfaces.
    pub matrix: String,
    pub primaries: String,
    pub transfer: String,
    pub range: String,
    pub chroma: String,
}

/// Дорожка контейнера для выбора в панели настроек.
#[derive(Debug, Clone)]
pub struct StreamInfo {
    /// Индекс потока в контейнере (для выбора дорожки).
    pub index: usize,
    /// Заголовок (`title` из метаданных) или имя файла.
    pub title: String,
    /// Код языка (rus, eng, …).
    pub language: String,
    /// Короткое имя кодека (aac, ass, subrip, …).
    pub codec: String,
    /// Частота дискретизации (аудио; 0 — не аудио).
    pub sample_rate: u32,
    /// Число каналов (аудио; 0 — не аудио).
    pub channels: u16,
    pub layout: String,
    pub bitrate_bps: Option<u64>,
    pub is_default: bool,
    pub is_forced: bool,
}

/// Списки дорожек контейнера (аудио и субтитры).
#[derive(Debug, Clone, Default)]
pub struct StreamLists {
    pub audio: Vec<StreamInfo>,
    pub subs: Vec<StreamInfo>,
}

/// Декодированное субтитровое событие (строка `Dialogue: ...` с абсолютными
/// временами в тексте; демультиплексор готовит её из пакета контейнера).
pub struct SubEvent {
    pub serial: u64,
    pub line: String,
}

/// Внешний файл субтитров (читается демультиплексором при открытии).
pub struct ExternalSub {
    pub name: String,
    /// Готовый ASS-текст (SRT конвертируется, .ass/.ssa — как есть).
    pub bytes: Vec<u8>,
}

/// Опции открытия видео (настройки HWAccel и выбранные дорожки).
#[derive(Debug, Clone, Default)]
pub struct VideoOpenOptions {
    pub external_pref: Option<String>,
    /// Пробовать аппаратный декодер (автономный откат на софт).
    pub hwaccel: bool,
    /// Предпочтительный аудиопоток (None — лучший, Some(None) — отключён).
    pub audio_pref: Option<Option<usize>>,
    /// Предпочтительная дорожка субтитров (None — лучшая; NoSubs — без субтитров).
    pub sub_pref: Option<Option<usize>>,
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
        Self {
            serial,
            pkt: pkt.take(),
        }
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
    /// Талон слота пула аппаратного переноса: умирает вместе с кадром и
    /// возвращает буфер NV12/P010 пулу (None — программный кадр).
    pub pool_slot: Option<hwaccel::PoolSlot>,
}

/// Сообщения очереди кадров: кадр или конец потока.
pub enum FrameMsg {
    Frame(VideoFrame),
    Eof(u64),
}

/// EOF must obey the same seek invalidation as ordinary packets.
pub enum PacketMsg {
    Data(OwnedPacket),
    Eof(u64),
}

/// Инициализированные части аудиоконвейера (передаются в UI-поток после
/// открытия; декодер работает в существующем потоке `player`).
pub struct AudioStreamInit {
    base_us: i64,
    blocked_video: Arc<AtomicU64>,
    pub pkt_rx: Receiver<PacketMsg>,
    pub codec: ffi::AvCodecCtx,
    pub swr: ffi::Swr,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_us: Option<u64>,
    /// Имя кодека и теги потока (панель «ⓘ»).
    pub codec_name: String,
    pub tags: Vec<(String, String)>,
}

/// Результат открытия сессии (передаётся demux-потоком в UI-поток).
struct SessionInit {
    info: VideoInfo,
    audio: Option<AudioStreamInit>,
    /// Дорожки контейнера (для панели настроек).
    streams: StreamLists,
    /// Вшитые шрифты (имя файла -> байты TTF/OTF).
    fonts: Vec<(String, Vec<u8>)>,
    /// Внешний файл субтитров рядом с видео (если найден).
    external: Option<ExternalSub>,
    /// Заголовок выбранной ASS-дорожки ([Script Info]/[V4+ Styles]).
    sub_extradata: Option<Vec<u8>>,
    /// Канал декодированных субтитров контейнера.
    sub_rx: Receiver<SubEvent>,
}

/// Аудио-декодер из видео-контейнера: пакеты приходят из единого demux-потока
/// по каналу; декодирование выполняется в существующем потоке `player`
/// (тот же `AudioOutput`/`AudioClock`), реализуя трейт [`AudioDecoder`].
pub struct ChannelAudioDecoder {
    delay_ms: Arc<AtomicI32>,
    base_us: i64,
    blocked_video: Arc<AtomicU64>,
    origin_us: i64,
    produced: u64,
    align_at: Option<i64>,
    skip: u64,
    silence: u64,
    held: Vec<f32>,
    pending: Option<PacketMsg>,
    pkt_rx: Receiver<PacketMsg>,
    codec: ffi::AvCodecCtx,
    swr: ffi::Swr,
    frame: ffi::AvFrame,
    sample_rate: u32,
    channels: u16,
    duration_us: Option<u64>,
    target_rate: u32,
    /// Характеристики дорожки (панель «ⓘ») — снимаются при открытии сессии.
    info: crate::media::audio_dec::TrackInfo,
    /// Общий счётчик поколений (свежее значение после seek — для отброса
    /// устаревшего backlog пакетов).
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
    fn new(
        init: AudioStreamInit,
        target_rate: u32,
        serial: Arc<AtomicU64>,
        delay_ms: Arc<AtomicI32>,
    ) -> Self {
        let my_serial = serial.load(Ordering::Relaxed);
        Self {
            delay_ms,
            base_us: init.base_us,
            blocked_video: init.blocked_video,
            origin_us: init.base_us,
            produced: 0,
            align_at: Some(init.base_us),
            skip: 0,
            silence: 0,
            held: Vec::new(),
            pending: None,
            pkt_rx: init.pkt_rx,
            codec: init.codec,
            swr: init.swr,
            frame: ffi::AvFrame::new(),
            sample_rate: init.sample_rate,
            channels: init.channels,
            duration_us: init.duration_us,
            target_rate,
            info: crate::media::audio_dec::TrackInfo {
                source_version: None,
                backend: "FFmpeg",
                codec: init.codec_name,
                sample_rate: init.sample_rate,
                channels: init.channels,
                duration_us: init.duration_us,
                bitrate_bps: None,
                bits_per_sample: None,
                file_size: 0,
                tags: init.tags,
            },
            serial,
            my_serial,
            src_eof: false,
            eof_flushed: false,
            scratch: Vec::new(),
        }
    }

    // Anchor once per seek or gap. Count output frames from this timestamp instead
    // of accumulating rounding errors on millisecond container time bases.
    fn convert_frame(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError> {
        // SAFETY: the decoder has just filled this frame and owns its planes.
        let frame = unsafe { &*self.frame.as_ptr() };
        let n = frame.nb_samples;
        if n <= 0 {
            return Ok(());
        }
        self.swr.validate_input(frame)?;
        if let Some(target) = self.align_at.take() {
            let pts = if frame.best_effort_timestamp != AV_NOPTS_VALUE {
                frame.best_effort_timestamp
            } else {
                frame.pts
            };
            if pts != AV_NOPTS_VALUE {
                // SAFETY: packet timestamps use the selected audio stream time base.
                let start =
                    unsafe { av::av_rescale_q(pts, (*self.codec.as_ptr()).pkt_timebase, AV_US) };
                (self.skip, self.silence) = audio_alignment(start, target, self.target_rate);
                tracing::debug!(target:"video", start, target, skip = self.skip, silence = self.silence, "audio timeline");
            }
        }
        let cap = (f64::from(n) * f64::from(self.target_rate) / f64::from(self.sample_rate.max(1)))
            .ceil() as usize
            + 64;
        self.resample(frame.extended_data as *mut *const u8, n, cap, out)
    }

    fn resample(
        &mut self,
        input: *mut *const u8,
        n: i32,
        cap: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AudioError> {
        self.scratch.resize(cap * 2, 0.0);
        let mut output = [self.scratch.as_mut_ptr().cast::<u8>()];
        // SAFETY: input is the held frame or null for drain. The output
        // pointer is obtained after resizing and remains valid for the call.
        let converted = unsafe {
            av::swr_convert(
                self.swr.as_mut_ptr(),
                output.as_mut_ptr(),
                cap as i32,
                input,
                n,
            )
        };
        if converted < 0 {
            return Err(ffmpeg_lazy::AvError::new(converted, "swr_convert").into());
        }
        let skipped = self.skip.min(converted as u64);
        self.skip -= skipped;
        let samples = &self.scratch[skipped as usize * 2..converted as usize * 2];
        self.produced = self.produced.saturating_add((samples.len() / 2) as u64);
        if self.silence != 0 {
            self.held.extend_from_slice(samples);
        } else {
            out.extend_from_slice(samples);
        }
        Ok(())
    }

    fn fill_silence(&mut self, out: &mut Vec<f32>) {
        let frames = self.silence.min(2048);
        self.silence -= frames;
        self.produced = self.produced.saturating_add(frames);
        out.resize(frames as usize * 2, 0.0);
    }

    fn bridge_video_backpressure(&mut self, out: &mut Vec<f32>) {
        // The demuxer cannot read more audio until video advances. Keep
        // the audio-master clock moving in small blocks. This is not EOF:
        // a sparse track can resume, so align its next PTS to the new cursor.
        if self.blocked_video.load(Ordering::Acquire) != self.my_serial
            || self.serial.load(Ordering::Acquire) != self.my_serial
        {
            return;
        }
        self.silence = 2048;
        self.fill_silence(out);
        let elapsed = u128::from(self.produced) * 1_000_000 / u128::from(self.target_rate.max(1));
        self.align_at = Some(
            self.origin_us
                .saturating_add(i64::try_from(elapsed).unwrap_or(i64::MAX)),
        );
    }
}

fn audio_alignment(start: i64, target: i64, rate: u32) -> (u64, u64) {
    // At most a single frame of PCM and a count are retained for late tracks.
    let frames = (u128::from(start.abs_diff(target)) * u128::from(rate) + 500_000) / 1_000_000;
    let frames = u64::try_from(frames).unwrap_or(u64::MAX);
    if start < target {
        (frames, 0)
    } else {
        (0, frames)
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

    fn track_info(&self) -> crate::media::audio_dec::TrackInfo {
        self.info.clone()
    }

    fn decode_next_packet(&mut self, out_pcm: &mut Vec<f32>) -> Result<DecodeStatus, AudioError> {
        out_pcm.clear();
        // Yield regularly during long GOP preroll so the audio worker can
        // observe another seek, switch or stop even with a full packet queue.
        for _ in 0..32 {
            if self.my_serial != self.serial.load(Ordering::Acquire) {
                return Ok(DecodeStatus::Progress);
            }
            if self.silence > 0 {
                self.fill_silence(out_pcm);
                return Ok(DecodeStatus::Progress);
            }
            if !self.held.is_empty() {
                std::mem::swap(out_pcm, &mut self.held);
                return Ok(DecodeStatus::Progress);
            }
            match ffi::receive_frame(self.codec.as_mut_ptr(), self.frame.as_mut_ptr()) {
                ffi::Receive::Frame => {
                    self.convert_frame(out_pcm)?;
                    if !out_pcm.is_empty() {
                        return Ok(DecodeStatus::Progress);
                    }
                }
                ffi::Receive::NeedInput => {
                    if self.src_eof {
                        return Err(AudioError::Ffmpeg(
                            "decoder requested input after EOF".into(),
                        ));
                    }
                    // A blocked demuxer cannot satisfy a wait. Poll the
                    // existing queue first, even at high playback speeds.
                    let timeout = if self.blocked_video.load(Ordering::Acquire) == self.my_serial {
                        Duration::ZERO
                    } else {
                        AUDIO_POLL
                    };
                    let message = match self.pending.take() {
                        Some(message) => message,
                        None => match self.pkt_rx.recv_timeout(timeout) {
                            Ok(message) => message,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                self.bridge_video_backpressure(out_pcm);
                                return Ok(DecodeStatus::Progress);
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                                return Ok(DecodeStatus::Eof);
                            }
                        },
                    };
                    let generation = match &message {
                        PacketMsg::Data(packet) => packet.serial,
                        PacketMsg::Eof(generation) => *generation,
                    };
                    if generation != self.serial.load(Ordering::Acquire) {
                        continue;
                    }
                    if generation != self.my_serial {
                        // A seek raced recv_timeout. The player has not reset
                        // its downstream buffers yet. Keep the first packet.
                        self.pending = Some(message);
                        return Ok(DecodeStatus::Progress);
                    }
                    let mut message = message;
                    let packet = match &mut message {
                        PacketMsg::Data(owned) => owned.pkt.as_ptr(),
                        PacketMsg::Eof(_) => core::ptr::null(),
                    };
                    // SAFETY: owned packet lives through send, null requests drain.
                    let code = unsafe { av::avcodec_send_packet(self.codec.as_mut_ptr(), packet) };
                    if code == AVERROR_EAGAIN {
                        self.pending = Some(message);
                    } else if code < 0 && code != AVERROR_EOF {
                        return Err(self
                            .codec
                            .decoder_error(code, "audio avcodec_send_packet")
                            .into());
                    } else if packet.is_null() {
                        self.src_eof = true;
                    }
                }
                ffi::Receive::Eof => {
                    // Drain swr only after all delayed decoder frames.
                    if !self.eof_flushed {
                        self.resample(core::ptr::null_mut(), 0, 4096, out_pcm)?;
                        if !out_pcm.is_empty() {
                            return Ok(DecodeStatus::Progress);
                        }
                        self.eof_flushed = true;
                    }
                    return Ok(DecodeStatus::Eof);
                }
                ffi::Receive::Err(code) => {
                    return Err(self
                        .codec
                        .decoder_error(code, "audio avcodec_receive_frame")
                        .into());
                }
            }
        }
        Ok(DecodeStatus::Progress)
    }

    fn seek(&mut self, pos_us: u64) -> Result<(), AudioError> {
        self.my_serial = self.serial.load(Ordering::Acquire);
        // Positive delay plays earlier source samples at this media time. The
        // DSP scales silence and PCM together after output-rate alignment.
        self.origin_us = self
            .base_us
            .saturating_sub(i64::from(self.delay_ms.load(Ordering::Relaxed)) * 1000)
            .saturating_add(i64::try_from(pos_us).unwrap_or(i64::MAX));
        self.produced = 0;
        self.align_at = Some(self.origin_us);
        self.skip = 0;
        self.silence = 0;
        self.held.clear();
        // SAFETY: exclusive decoder and resampler ownership. Reinitializing
        // swr discards filter delay from the previous generation.
        unsafe { av::avcodec_flush_buffers(self.codec.as_mut_ptr()) };
        let code = unsafe { av::swr_init(self.swr.as_mut_ptr()) };
        if code < 0 {
            return Err(ffmpeg_lazy::AvError::new(code, "swr_init after seek").into());
        }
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
    audio_delay_ms: Arc<AtomicI32>,
    pub subtitle_delay_ms: Arc<AtomicI32>,
    seek_us: Arc<AtomicU64>,
    error_rx: Receiver<String>,
    /// Очередь готовых кадров (потребитель — VideoPass в UI-потоке).
    pub frame_rx: Receiver<FrameMsg>,
    /// Счётчик поколений (потребитель отбрасывает кадры старых поколений).
    pub serial: Arc<AtomicU64>,
    /// Last generation drained by the video decoder. MAX means none.
    pub eof: Arc<AtomicU64>,
    /// Флаг остановки сессии: видео-поток проверяет его при забитом кадровом
    /// буфере (иначе Drop с join повис бы на заблокированной отправке).
    quit: Arc<AtomicBool>,
    pub info: VideoInfo,
    /// Дорожки контейнера (для панели настроек).
    pub streams: StreamLists,
    /// Вшитые шрифты (имя файла -> байты TTF/OTF).
    pub fonts: Vec<(String, Vec<u8>)>,
    /// Внешний файл субтитров рядом с видео (если найден).
    pub external_sub: Option<ExternalSub>,
    /// Заголовок выбранной ASS-дорожки ([Script Info]/[V4+ Styles]).
    pub sub_extradata: Option<Vec<u8>>,
    /// Канал декодированных субтитров контейнера.
    pub sub_rx: Receiver<SubEvent>,
    /// Аудио-декодер (None — видео без звуковой дорожки).
    pub audio_decoder: Option<ChannelAudioDecoder>,
    /// Факт активного аппаратного декодирования (откат HW->SW сбрасывает).
    /// Панель «ⓘ» показывает актуальное состояние по этому флагу.
    pub hw_flag: Arc<AtomicBool>,
}

pub type VideoOpen = JoinHandle<anyhow::Result<VideoSession>>;

struct Worker {
    thread: JoinHandle<()>,
    _device: Option<hwaccel::DeviceLease>,
}

static WORKERS: std::sync::Mutex<Vec<Worker>> = std::sync::Mutex::new(Vec::new());

// Keep ownership even when a native read, decode or teardown ignores
// cancellation. Reap completed threads before opening more. Bound the total
// across rapid switches, with headroom for retiring sessions.
fn spawn_worker(
    name: &str,
    device: Option<hwaccel::DeviceLease>,
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    if workers.len() >= 8 && !workers.iter().any(|worker| worker.thread.is_finished()) {
        return Err(std::io::Error::other(
            "предыдущие видеопотоки ещё завершаются",
        ));
    }
    // is_finished can precede native TLS teardown. Leave handles and
    // leases registered until the replacement thread exists.
    let (tx, rx) = bounded::<Vec<Worker>>(1);
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            // No driver teardown under the registry lock or on the UI thread.
            if let Ok(retired) = rx.recv() {
                for worker in retired {
                    let _ = worker.thread.join();
                }
            }
            run();
        })?;
    let retired = workers
        .extract_if(.., |worker| worker.thread.is_finished())
        .collect();
    workers.push(Worker {
        thread,
        _device: device,
    });
    drop(workers);
    // The receiver's first action is waiting for this single handoff.
    let _ = tx.send(retired);
    Ok(())
}

/// Only after event-loop exit and session cancellation. During normal file
/// switches cleanup stays asynchronous. At process exit the native loader
/// can unload the VA driver while FFmpeg is still using its worker threads.
pub fn finish_workers(unused: Option<VideoOpen>) -> anyhow::Result<()> {
    // On window setup failure, allow the CLI opener to reach its own
    // cancellation deadline before counting the worker shutdown budget.
    let budget = Duration::from_secs(5)
        + if unused.is_some() {
            OPEN_TIMEOUT
        } else {
            Duration::ZERO
        };
    let (done, completion) = bounded(1);
    let reaper = std::thread::Builder::new()
        .name("video-shutdown".into())
        .spawn(move || {
            // Drop the unopened session before waiting for its workers.
            let mut ok = unused.is_none_or(|opener| opener.join().is_ok());
            loop {
                // A finishing demux can still register its decoder. Never hold
                // the registry lock across join, and check again after each one.
                let worker = WORKERS.lock().unwrap_or_else(|e| e.into_inner()).pop();
                let Some(worker) = worker else { break };
                ok &= worker.thread.join().is_ok();
            }
            ok &= hwaccel::finish_device_open();
            let _ = done.send(ok);
        })?;
    // A native driver can ignore cancellation. Report the failure instead
    // of waiting forever or forcibly destroying another thread's objects.
    let ok = wait_for_shutdown(&completion, budget)?;
    anyhow::ensure!(reaper.join().is_ok() && ok, "video worker panicked");
    Ok(())
}

// Terminal shutdown only. Never use this for ordinary media switches.
fn wait_for_shutdown(completion: &Receiver<bool>, budget: Duration) -> anyhow::Result<bool> {
    let result = completion.recv_timeout(budget);
    #[cfg(target_os = "linux")]
    if let Err(crossbeam_channel::RecvTimeoutError::Timeout) = result {
        // A live VA worker can still execute driver code while normal process
        // exit unloads Mesa. Report failure and skip user-space exit handlers.
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            b"video shutdown incomplete: native worker timeout\n",
        );
        // SAFETY: the event loop has exited and cancellation and the bounded
        // join have failed. _exit takes only a status and terminates all threads.
        unsafe { libc::_exit(1) }
    }
    result.map_err(|e| anyhow::anyhow!("video shutdown incomplete: {e}"))
}

/// Fixture tests share the same process-wide native worker registry.
#[cfg(test)]
pub(super) fn fixture_workers() -> impl Drop {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct Fixture {
        _guard: std::sync::MutexGuard<'static, ()>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let result = finish_workers(None);
            if !std::thread::panicking() {
                result.expect("native video shutdown");
            }
        }
    }
    Fixture {
        _guard: SERIAL.lock().unwrap_or_else(|e| e.into_inner()),
    }
}

impl VideoSession {
    /// Открыть файл и запустить конвейер (demux + видео-потоки). Блокирует
    /// UI-поток до готовности demux (локальные файлы — десятки мс).
    pub fn open(path: &Path, output_rate: u32, opts: VideoOpenOptions) -> anyhow::Result<Self> {
        // Инвариант №2: инициализация FFmpeg строго здесь.
        ffmpeg_lazy::FfmpegRuntime::get().map_err(|e| anyhow::anyhow!("ffmpeg: {e}"))?;

        let seek_us = Arc::new(AtomicU64::new(0));
        let (ready_tx, ready_rx) = bounded::<Result<SessionInit, String>>(1);
        let (error_tx, error_rx) = bounded(1);
        let (frame_tx, frame_rx) = bounded::<FrameMsg>(FRAME_QUEUE);
        let (video_pkt_tx, video_pkt_rx) = bounded::<PacketMsg>(VIDEO_PKT_QUEUE);
        let (sub_tx, sub_rx) = bounded::<SubEvent>(SUB_EVENT_QUEUE);
        let serial = Arc::new(AtomicU64::new(0));
        let eof = Arc::new(AtomicU64::new(u64::MAX));
        let quit = Arc::new(AtomicBool::new(false));
        let hw_flag = Arc::new(AtomicBool::new(false));

        let demux_path = path.to_path_buf();
        {
            let seek_us = Arc::clone(&seek_us);
            let serial = Arc::clone(&serial);
            let eof = Arc::clone(&eof);
            let quit = Arc::clone(&quit);
            let hw_flag = Arc::clone(&hw_flag);
            spawn_worker("video-demux", None, move || {
                demux_thread(
                    &demux_path,
                    output_rate,
                    seek_us,
                    ready_tx,
                    error_tx,
                    frame_tx,
                    video_pkt_tx,
                    video_pkt_rx,
                    sub_tx,
                    sub_rx,
                    serial,
                    eof,
                    quit,
                    hw_flag,
                    opts,
                )
            })?;
        }

        // Ожидание открытия файла (UI-поток блокируется — локальные файлы
        // открываются быстро; сетевые протоколы сознательно не в приоритете).
        let init = ready_rx
            .recv_timeout(OPEN_TIMEOUT)
            .map_err(|_| {
                quit.store(true, Ordering::Relaxed);
                anyhow::anyhow!("demux-поток не ответил (таймаут {OPEN_TIMEOUT:?})")
            })?
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let audio_delay_ms = Arc::new(AtomicI32::new(0));
        let audio_decoder = init.audio.map(|a| {
            ChannelAudioDecoder::new(
                a,
                output_rate,
                Arc::clone(&serial),
                Arc::clone(&audio_delay_ms),
            )
        });

        tracing::info!(
            target: "video",
            path = %path.display(),
            width = init.info.width,
            height = init.info.height,
            fps = format!("{:.3}", init.info.fps),
            has_audio = init.info.has_audio,
            audio_index = ?init.info.audio_index,
            sub_index = ?init.info.sub_index,
            hw_configured = init.info.hw_active,
            rotation = format!("{:.1}", init.info.rotation_deg),
            fonts = init.fonts.len(),
            subs = init.streams.subs.len(),
            "видео-конвейер запущен"
        );

        Ok(Self {
            audio_delay_ms,
            subtitle_delay_ms: Arc::new(AtomicI32::new(0)),
            seek_us,
            error_rx,
            frame_rx,
            serial,
            eof,
            quit,
            info: init.info,
            streams: init.streams,
            fonts: init.fonts,
            external_sub: init.external,
            sub_extradata: init.sub_extradata,
            sub_rx: init.sub_rx,
            audio_decoder,
            hw_flag,
        })
    }

    pub fn delays_ms(&self) -> (i32, i32) {
        (
            self.audio_delay_ms.load(Ordering::Relaxed),
            self.subtitle_delay_ms.load(Ordering::Relaxed),
        )
    }

    /// The UI owns both values and publishes changes before the seek serial.
    pub fn set_delays_ms(&self, (audio, subtitles): (i32, i32)) {
        self.audio_delay_ms
            .store(audio.clamp(-2000, 2000), Ordering::Relaxed);
        self.subtitle_delay_ms
            .store(subtitles.clamp(-2000, 2000), Ordering::Relaxed);
    }

    /// Перемотка: инкремент поколения + seek демультиплексора.
    pub fn seek(&self, pos_us: u64) {
        // Single UI producer. Publish the destination before invalidating queued work.
        // Drain before publishing, so we never consume a new-generation frame.
        for _ in 0..FRAME_QUEUE {
            if self.frame_rx.try_recv().is_err() {
                break;
            }
        }
        for _ in 0..SUB_EVENT_QUEUE {
            if self.sub_rx.try_recv().is_err() {
                break;
            }
        }
        // Include delayed packets on the other side of a keyframe.
        // The player clock and frame selector keep the requested position.
        let (audio, subs) = self.delays_ms();
        let preroll = audio.max(subs).max(0) as u64 * 1000;
        self.seek_us
            .store(pos_us.saturating_sub(preroll), Ordering::Relaxed);
        self.serial.fetch_add(1, Ordering::Release);
    }

    /// Конец видео-потока (для авто-переключения трека, если нет аудио).
    pub fn is_ended(&self) -> bool {
        self.eof.load(Ordering::Acquire) == self.serial.load(Ordering::Acquire)
    }

    /// First fatal playback failure, delivered once and independent of EOF.
    pub fn take_error(&self) -> Option<String> {
        self.error_rx.try_recv().ok()
    }
}

fn fail_session(quit: &AtomicBool, tx: &Sender<String>, error: String) {
    if !quit.swap(true, Ordering::AcqRel) {
        tracing::error!(target: "video", %error, "воспроизведение остановлено");
        let _ = tx.try_send(error);
    }
}

impl Drop for VideoSession {
    fn drop(&mut self) {
        // Each session owns disjoint queues and contexts. Native cleanup is
        // performed by the owner threads, never by blocking the UI on a join.
        self.quit.store(true, Ordering::Release);
    }
}

/// End of the previous *displayed-order* decoder frame, in stream ticks.
/// MPEG-PS can omit the last PTS and the decoder has no next packet at
/// drain. Never use packet DTS for presentation, especially with B-frames.
#[derive(Default)]
struct PresentationTime {
    next: Option<i64>,
}

impl PresentationTime {
    fn ticks(&mut self, best: i64, pts: i64, duration: i64) -> Option<i64> {
        let current = if best != AV_NOPTS_VALUE {
            best
        } else if pts != AV_NOPTS_VALUE {
            pts
        } else {
            self.next?
        };
        // Without a usable duration hold the last timestamp. Do not invent
        // a cadence or clamp later explicit timestamps to the prediction.
        self.next = Some(current.checked_add(duration.max(0)).unwrap_or(current));
        Some(current)
    }

    fn frame_us(&mut self, f: &av::AVFrame, time_base: av::AVRational, base_us: i64) -> u64 {
        let Some(ticks) = self.ticks(f.best_effort_timestamp, f.pts, f.duration) else {
            return 0;
        };
        // SAFETY: pkt_timebase on both the initial and fallback decoder is
        // the stream time base. Rescale once after adding the duration.
        let us = unsafe { av::av_rescale_q(ticks, time_base, AV_US) };
        us.saturating_sub(base_us).max(0) as u64
    }
}

/// MPEG-PS and TS can land on a non-key packet even with BACKWARD, and
/// FLV may have no seek index. Remember only observed random-access points
/// from this open input. The first is retained for rewind on long files.
#[derive(Default)]
struct SeekAnchors(VecDeque<(i64, i64)>);

impl SeekAnchors {
    fn record(&mut self, pts: i64, dts: i64) {
        if pts == AV_NOPTS_VALUE || dts == AV_NOPTS_VALUE || dts > pts {
            return;
        }
        if self.0.contains(&(pts, dts)) {
            return;
        }
        if self.0.len() == 32 {
            self.0.remove(1);
        }
        self.0.push_back((pts, dts));
    }

    fn seek_ticks(&self, target: i64, limit: i64) -> i64 {
        // Keep extra preroll within the interleave/reorder allowance of a
        // paused audio queue. Do not scan from the start on a distant seek.
        let Some(&(_, dts)) = self
            .0
            .iter()
            .filter(|&&(pts, _)| pts <= target)
            .max_by_key(|&&(pts, _)| pts)
        else {
            return target;
        };
        if target.saturating_sub(dts) <= limit {
            dts
        } else {
            target
        }
    }
}

// A failed transfer can precede the very first frame of a single-GOP
// file. Hold the most recent keyframe and following compressed packets,
// without copying payloads. Oversized GOPs revert to waiting for a keyframe.
#[derive(Default)]
struct RecoveryGop {
    packets: VecDeque<PacketMsg>,
    bytes: usize,
}

impl RecoveryGop {
    fn remember(&mut self, packet: OwnedPacket) {
        // SAFETY: packet owns this immutable packet header.
        let p = unsafe { &*packet.pkt.as_ptr() };
        if p.flags & av::AV_PKT_FLAG_KEY != 0 {
            self.packets.clear();
            self.bytes = 0;
        } else if self.packets.is_empty() {
            return;
        }
        self.bytes = self.bytes.saturating_add(p.size.max(0) as usize);
        if self.packets.len() >= VIDEO_PKT_QUEUE || self.bytes > 16 * 1024 * 1024 {
            self.packets.clear();
            return;
        }
        self.packets.push_back(PacketMsg::Data(packet));
    }
}

/// Видеопоток: декодирование пакетов в кадры и публикация в очередь
/// (capacity 4 — обратное давление на demux-поток). Аппаратные кадры
/// переносятся в системную память через пул; устойчивый сбой hw-декодера
/// (ошибки переноса/декодирования) переоткрывает программный декодер из
/// копии параметров потока, и до ближайшего ключевого кадра пакеты
/// пропускаются — новый декодер без DPB не может декодировать середину GOP
/// (каскад «Could not find ref with POC» до ключевого кадра).
#[allow(clippy::too_many_arguments)]
// unused_assignments: сбросы счётчиков внутри macro_rules! (drain/fallback)
// на ветках, где линт не видит последующее чтение (следующий кадр сбрасывает
// снова) — поток данных через макрос корректен, ложное срабатывание.
#[allow(unused_assignments)]
fn video_thread(
    mut codec: ffi::AvCodecCtx,
    mut codec_params: ffi::AvCodecParams,
    mut hw: bool,
    pkt_rx: Receiver<PacketMsg>,
    frame_tx: Sender<FrameMsg>,
    error_tx: Sender<String>,
    serial: Arc<AtomicU64>,
    eof: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
    hw_flag: Arc<AtomicBool>,
    time_base: av::AVRational,
    base_us: i64,
    #[cfg(test)] inject_device_loss_at_us: Option<u64>,
) {
    // SAFETY: this worker owns the live decoder. System transform failures
    // are fatal until a flush, unlike recoverable FFmpeg packet errors.
    let codec_id = unsafe { (*codec.as_ptr()).codec_id };
    let system_decoder = hwaccel::system_decoder(codec_id).is_some();
    let failed_transform = |generation, code, operation: &str| {
        if system_decoder && serial.load(Ordering::Acquire) == generation {
            let err = hwaccel::decoder_error(codec_id, code, operation);
            fail_session(&quit, &error_tx, err.to_string());
            true
        } else {
            false
        }
    };
    let mut frame = ffi::AvFrame::new();
    let mut pool = hwaccel::HwFramePool::new();
    let mut my_serial = 0;
    let mut recovery = RecoveryGop::default();
    let mut replay = VecDeque::new();
    let mut replay_until = None;
    let mut eof_sent = None;
    let mut decode_errors: u32 = 0;
    /// Порог подряд идущих ошибок декодирования до отката на софт.
    const HW_ERROR_LIMIT: u32 = 60;
    /// Окно хронических ошибок: минимум пакетов до оценки доли ошибок.
    const HW_ERROR_RATE_WINDOW: u32 = 120;
    /// Порог доли ошибок в окне (%): хроническая несовместимость потока с
    /// hw-декодером (например, NVDEC VA-API на записях с длинными ссылками)
    /// даёт перемежающиеся ошибки — «60 подряд» не срабатывает, а поток
    /// разваливается (пропуски кадров, регрессии PTS). Откат на софт.
    const HW_ERROR_RATE_PERCENT: u32 = 25;
    /// Серия пакетов без единого кадра на выходе: декодер МОЛЧА пропускает
    /// недекодируемые кадры (RPS-отказы не возвращают код ошибки) — счётчики
    /// ошибок API пусты. Для потоков с B-кадрами задержка выхода ≤ ~16
    /// пакетов, порог 45 безопасен.
    const HW_SILENT_PKT_LIMIT: u32 = 45;
    /// Регрессия PTS выхода hw-декодера, трактуемая как фатальная (мкс):
    /// выход декодера обязан быть монотонным в порядке показа.
    const HW_PTS_REGRESSION_LIMIT: u64 = 50_000;
    /// Порог подряд идущих ошибок переноса hw->sw до отката на софт.
    /// Единичный транзиентный сбой VA-API — это потеря одного кадра
    /// (ссылки декодера целы, POC-каскада не будет); постоянная деградация
    /// (формат/драйвер) даёт подряд идущие отказы.
    const TRANSFER_ERROR_LIMIT: u32 = 10;
    /// Повторные попытки переноса одного кадра (транзиентные сбои VA-API).
    const TRANSFER_RETRIES: u32 = 2;

    let mut transfer_errors: u32 = 0;
    let mut previous_format = None;
    // Накопительные счётчики поколения (пакеты/ошибки) для оценки доли
    // ошибок hw-декодера; сбрасываются на seek и при откате на софт.
    let mut gen_pkts: u32 = 0;
    let mut gen_errors: u32 = 0;
    // Пакеты подряд без единого кадра на выходе (молчаливые пропуски).
    let mut pkts_since_frame: u32 = 0;
    // Диагностика: pts первого пакета после отката на софт.
    let mut first_after_fallback = false;
    // Пропуск пакетов до ближайшего ключевого кадра после отката HW->SW
    // посреди потока (новый декодер открывается без DPB).
    let mut await_keyframe = false;
    let mut skipped_pkts: u64 = 0;
    // Последний выданный PTS (в порядке показа): декодер обязан отдавать
    // кадры в монотонном PTS-порядке; регрессия без нового поколения (seek)
    // — аномалия контейнера/декодера, источник «отмоток» и дёрганого темпа.
    let mut last_pts_us: Option<u64> = None;
    let mut presentation = PresentationTime::default();

    // Откат на программный декодер: пересоздать контекст из копии параметров.
    macro_rules! fallback_to_sw {
        ($reason:expr) => {{
            hw = false;
            // Факт активного режима для панели «ⓘ»: софт с этого момента.
            hw_flag.store(false, Ordering::Relaxed);
            decode_errors = 0;
            gen_pkts = 0;
            gen_errors = 0;
            pkts_since_frame = 0;
            first_after_fallback = true;
            // Новый декодер не имеет DPB: пакеты с середины GOP декодировать
            // нельзя — пропуск до ближайшего ключевого кадра.
            replay = std::mem::take(&mut recovery.packets);
            replay_until = last_pts_us;
            presentation = PresentationTime::default();
            await_keyframe = replay.is_empty();
            skipped_pkts = 0;
            // SAFETY: codec_params — валидная копия параметров потока.
            match ffi::AvCodecCtx::open_decoder_par(codec_params.as_mut_ptr(), time_base, None) {
                Ok(new_codec) => {
                    codec = new_codec;
                    tracing::info!(target: "video", reason = $reason, "hwaccel: откат на программный декодер");
                }
                Err(err) => {
                    fail_session(&quit, &error_tx, format!("Не удалось открыть программный видеодекодер: {err}"));
                    return;
                }
            }
        }};
    }

    // Дренаж готовых кадров декодера (до EAGAIN/EOF). Повторный вход
    // безопасен: после NeedInput декодер пуст. `$on_transfer_err` — действие
    // после отката из-за отказа переноса (continue — в потоке пакетов,
    // break — в дренаже EOF). Перенос одного кадра повторяется
    // TRANSFER_RETRIES раз: транзиентный сбой VA-API не должен ронять кадр.
    macro_rules! drain_frames {
        ($on_transfer_err:stmt) => {
            loop {
                if quit.load(Ordering::Acquire) {
                    return;
                }
                if my_serial != serial.load(Ordering::Acquire) {
                    break;
                }
                match ffi::receive_frame(codec.as_mut_ptr(), frame.as_mut_ptr()) {
                    ffi::Receive::Frame => {
                        decode_errors = 0;
                        pkts_since_frame = 0;
                        // SAFETY: перемещение заполненного кадра.
                        let owned_frame = unsafe { ffi::AvFrame::take_from(frame.as_mut_ptr()) };
                        // SAFETY: декодер вернул заполненный AVFrame.
                        let input_format = unsafe { (*owned_frame.as_ptr()).format };
                        // get_format can choose software even with a configured device.
                        // A subsequent format change can switch back to hardware.
                        if previous_format.is_none() {
                            crate::prof::mark_once("video: first decoded frame");
                        }
                        // SAFETY: the decoder returned an owned frame. On a
                        // hardware frame read the timestamp before transfer.
                        let pts_us = unsafe {
                            presentation.frame_us(&*owned_frame.as_ptr(), time_base, base_us)
                        };
                        // Keep a recovery GOP while simulating a device. From
                        // the loss point on, real transfer of the software
                        // AVFrame fails because it lacks hw_frames_ctx.
                        #[cfg(test)]
                        let simulated = inject_device_loss_at_us.filter(|_| hw);
                        hw = hwaccel::is_hw_format(input_format);
                        let transfer = hw;
                        #[cfg(test)]
                        let transfer = if let Some(start) = simulated {
                            hw = true;
                            pts_us >= start
                        } else {
                            transfer
                        };
                        let msg = if transfer {
                            // Аппаратный кадр: перенос в системную память
                            // (NV12/P010) через пул переиспользуемых буферов.
                            let mut transferred = None;
                            for attempt in 0..=TRANSFER_RETRIES {
                                match pool.transfer(&owned_frame) {
                                    Ok(pair) => {
                                        transferred = Some(pair);
                                        break;
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            target: "video",
                                            error = %err,
                                            attempt = attempt + 1,
                                            "перенос hw-кадра не удался (повтор)"
                                        );
                                    }
                                }
                            }
                            match transferred {
                                Some((sw_frame, slot)) => {
                                    transfer_errors = 0;
                                    if previous_format.is_none() {
                                        crate::prof::mark_once("video: first hardware transfer");
                                    }
                                    drop(owned_frame);
                                    FrameMsg::Frame(VideoFrame {
                                        frame: sw_frame,
                                        pts_us,
                                        serial: my_serial,
                                        pool_slot: Some(slot),
                                    })
                                }
                                None => {
                                    drop(owned_frame);
                                    transfer_errors += 1;
                                    if transfer_errors >= TRANSFER_ERROR_LIMIT {
                                        fallback_to_sw!("устойчивые ошибки переноса hw-кадров");
                                        $on_transfer_err
                                    }
                                    // Кадр потерян (короткий пропуск при
                                    // показе), но ссылки декодера целы.
                                    continue;
                                }
                            }
                        } else {
                            transfer_errors = 0;
                            FrameMsg::Frame(VideoFrame {
                                frame: owned_frame,
                                pts_us,
                                serial: my_serial,
                                pool_slot: None,
                            })
                        };
                        // Монотонность PTS выхода (порядок показа): pkt_dts
                        // не используется (с B-кадрами DTS прыгает назад),
                        // pkt_timebase = time_base потока — регрессия здесь
                        // значит аномалию штампов.
                        if let FrameMsg::Frame(vf) = &msg {
                            if replay_until.is_some_and(|pts| vf.pts_us <= pts) {
                                continue;
                            }
                            replay_until = None;
                            if previous_format != Some(input_format) {
                                previous_format = Some(input_format);
                                let transferred = vf.pool_slot.is_some();
                                hw_flag.store(transferred, Ordering::Relaxed);
                                // SAFETY: vf удерживает кадр до отправки потребителю.
                                let output = unsafe { &*vf.frame.as_ptr() };
                                tracing::info!(
                                    target: "video",
                                    backend = if transferred { hwaccel::backend_name() } else if system_decoder { "media-foundation" } else { "software" },
                                    input_format,
                                    output_format = %pix_fmt_name(output.format),
                                    side_data = output.nb_side_data,
                                    "видео: формат декодированного кадра"
                                );
                            }
                            if let Some(prev) = last_pts_us
                                && vf.pts_us < prev
                            {
                                let delta = prev - vf.pts_us;
                                tracing::warn!(
                                    target: "video",
                                    prev_us = prev,
                                    pts_us = vf.pts_us,
                                    delta_us = delta,
                                    gen = my_serial,
                                    hw,
                                    decode_errors,
                                    "видео: PTS выхода декодера откатился назад без seek"
                                );
                                // Регрессия PTS от hw-декодера — кадры
                                // теряются/выдаются вне порядка показа
                                // (молчаливые RPS-отказы): поток несовместим
                                // с hw, дальше только хуже — откат на софт.
                                if hw && delta >= HW_PTS_REGRESSION_LIMIT {
                                    fallback_to_sw!("регрессия PTS выхода hw-декодера");
                                    break;
                                }
                            }
                            last_pts_us = Some(vf.pts_us);
                        }
                        if !send_frame(&frame_tx, msg, &quit, &serial) {
                            return; // потребитель ушёл или сессия остановлена
                        }
                    }
                    ffi::Receive::NeedInput | ffi::Receive::Eof => break,
                    ffi::Receive::Err(code) => {
                        if failed_transform(my_serial, code, "avcodec_receive_frame") {
                            return;
                        }
                        decode_errors += 1;
                        gen_errors += 1;
                        tracing::warn!(target: "video", code, "ffmpeg: видеокадр пропущен (receive_frame)");
                        break;
                    }
                }
            }
        };
    }

    while !quit.load(Ordering::Acquire) {
        match replay.pop_front().map_or_else(|| pkt_rx.recv(), Ok) {
            Ok(PacketMsg::Data(mut owned)) => {
                eof_sent = None;
                // Устаревший пакет: seek уже сдвинул serial, а очередь пакетов
                // ещё полна пакетов прежнего поколения (FIFO, до ~256 штук).
                // Сверка с ТЕКУЩИМ serial (а не с защёлкнутым my_serial)
                // отбрасывает backlog сразу — иначе после seek декодируется
                // до ~4 с мусора (лаг seek), а кадры рассинхронизированы.
                if owned.serial != serial.load(Ordering::Acquire) {
                    continue;
                }
                let s = owned.serial;
                if s > my_serial {
                    // Новое поколение: сброс декодера (после seek; пакеты
                    // начинаются с ключевого кадра). Монотонность PTS
                    // контролируется заново — позиция после seek может быть
                    // ниже прежней.
                    my_serial = s;
                    decode_errors = 0;
                    transfer_errors = 0;
                    gen_pkts = 0;
                    gen_errors = 0;
                    pkts_since_frame = 0;
                    await_keyframe = false;
                    last_pts_us = None;
                    presentation = PresentationTime::default();
                    recovery.packets.clear();
                    replay_until = None;
                    // SAFETY: эксклюзивный доступ к контексту.
                    unsafe { av::avcodec_flush_buffers(codec.as_mut_ptr()) };
                }
                // Пропуск до ближайшего ключевого кадра после отката HW->SW
                // посреди GOP: декодирование mid-GOP пакетов новым декодером
                // даёт каскад «Could not find ref with POC» и фриз до
                // ключевого кадра (а без декодирования — те же позиции
                // показа, но без спама ошибок и порчи состояния декодера).
                if await_keyframe {
                    // SAFETY: чтение флагов валидного пакета.
                    let is_key = unsafe { (*owned.as_mut_ptr()).flags } & av::AV_PKT_FLAG_KEY != 0;
                    if !is_key {
                        skipped_pkts += 1;
                        continue;
                    }
                    await_keyframe = false;
                    tracing::info!(
                        target: "video",
                        skipped = skipped_pkts,
                        "ключевой кадр после отката — декодирование возобновлено"
                    );
                    skipped_pkts = 0;
                }
                // Отправка с защитой от EAGAIN: EAGAIN означает «сначала
                // выгреби вывод» — после Err-брейка дренаж мог не дойти до
                // конца. Молча выкинуть пакет здесь нельзя: потеря одного
                // опорного кадра = каскад «Could not find ref with POC»
                // до следующего ключевого.
                gen_pkts = gen_pkts.saturating_add(1);
                if first_after_fallback {
                    first_after_fallback = false;
                    // SAFETY: чтение штампов валидного пакета.
                    let pts = unsafe { (*owned.as_mut_ptr()).pts };
                    tracing::debug!(target: "video", pts, "первый пакет после отката");
                }
                let mut code =
                    unsafe { av::avcodec_send_packet(codec.as_mut_ptr(), owned.as_mut_ptr()) };
                if code == AVERROR_EAGAIN {
                    drain_frames!(continue);
                    if !replay.is_empty() {
                        replay.push_back(PacketMsg::Data(owned));
                        continue;
                    }
                    if await_keyframe {
                        // В дренаже сработал откат HW->SW: mid-GOP пакет
                        // свежему декодеру не даём (см. await_keyframe выше).
                        continue;
                    }
                    // SAFETY: контекст и пакет валидны (повтор после дренажа).
                    code =
                        unsafe { av::avcodec_send_packet(codec.as_mut_ptr(), owned.as_mut_ptr()) };
                }
                if code < 0 && code != AVERROR_EAGAIN {
                    if failed_transform(my_serial, code, "avcodec_send_packet") {
                        return;
                    }
                    decode_errors += 1;
                    gen_errors += 1;
                    tracing::warn!(target: "video", code, "ffmpeg: видеопакет пропущен (send_packet)");
                }
                if hw {
                    recovery.remember(owned);
                }
                // Выгребаем все готовые кадры.
                drain_frames!(continue);
                if hw && decode_errors >= HW_ERROR_LIMIT {
                    // Устойчивый сбой аппаратного декодера (профиль/битрейт).
                    fallback_to_sw!("устойчивые ошибки декодирования");
                }
                if hw {
                    pkts_since_frame += 1;
                    if pkts_since_frame >= HW_SILENT_PKT_LIMIT {
                        // Декодер молча пропускает кадры (RPS-отказы без
                        // кода ошибки) — поток несовместим с hw.
                        fallback_to_sw!("декодер молча пропускает кадры");
                    }
                }
                if hw
                    && gen_pkts >= HW_ERROR_RATE_WINDOW
                    && gen_errors * 100 > gen_pkts * HW_ERROR_RATE_PERCENT
                {
                    // Хроническая несовместимость hw-декодера с потоком
                    // (перемежающиеся ошибки при живом декодировании).
                    fallback_to_sw!("хронические ошибки hw-декодирования");
                }
            }
            Ok(PacketMsg::Eof(generation)) => {
                if generation != serial.load(Ordering::Acquire) {
                    continue;
                }
                if generation != my_serial {
                    // A seek straight to EOF may have no intervening packet.
                    recovery.packets.clear();
                    my_serial = generation;
                    last_pts_us = None;
                    presentation = PresentationTime::default();
                    replay_until = None;
                    unsafe { av::avcodec_flush_buffers(codec.as_mut_ptr()) };
                }
                // Маркер конца потока: сброс декодера и дренаж кадров.
                if eof_sent != Some(generation) {
                    eof_sent = Some(generation);
                    // SAFETY: null-пакет = сброс декодера.
                    let code =
                        unsafe { av::avcodec_send_packet(codec.as_mut_ptr(), core::ptr::null()) };
                    if code < 0 && code != AVERROR_EOF {
                        if failed_transform(my_serial, code, "avcodec_send_packet(flush)") {
                            return;
                        }
                        tracing::warn!(target: "video", code, "ffmpeg: сброс видеодекодера (EOF)");
                    }
                    drain_frames!(break);
                    // A device can fail fewer than TRANSFER_ERROR_LIMIT frames
                    // before EOF. Replay the cached GOP even after earlier
                    // successful frames. replay_until skips the emitted prefix.
                    if hw
                        && (last_pts_us.is_none() || transfer_errors > 0)
                        && !recovery.packets.is_empty()
                    {
                        fallback_to_sw!("нет выходных кадров в конце потока");
                    }
                    if !replay.is_empty() {
                        replay.push_back(PacketMsg::Eof(generation));
                        continue;
                    }
                    recovery.packets.clear();
                    eof.store(generation, Ordering::Release);
                    if !send_frame(&frame_tx, FrameMsg::Eof(generation), &quit, &serial) {
                        return;
                    }
                }
            }
            Err(crossbeam_channel::RecvError) => return, // конвейер остановлен
        }
    }
}

/// Отправка кадра в очередь с ожиданием места, но без вечной блокировки:
/// при остановке сессии (`quit`) или уходе потребителя — отказ. Возвращает
/// `true`, если кадр отправлен. Телеметрия: длительное ожидание = кадровый
/// буфер забит (рендер не выгребает — диагностика фризов).
fn send_frame(
    frame_tx: &Sender<FrameMsg>,
    mut msg: FrameMsg,
    quit: &AtomicBool,
    serial: &AtomicU64,
) -> bool {
    let (generation, pts) = match &msg {
        FrameMsg::Frame(frame) => (frame.serial, Some(frame.pts_us)),
        FrameMsg::Eof(generation) => (*generation, None),
    };
    let t0 = Instant::now();
    loop {
        if generation != serial.load(Ordering::Acquire) {
            return true;
        }
        match frame_tx.try_send(msg) {
            Ok(()) => {
                let wait = t0.elapsed();
                if let Some(pts_us) = pts {
                    // This timestamp follows any hardware download and queue
                    // backpressure. wait_us spans the latter only.
                    tracing::trace!(target: "koma_decode", serial = generation, pts_us,
                        wait_us = wait.as_micros() as u64, queued = frame_tx.len(), "frame sent");
                }
                if wait > Duration::from_millis(20) {
                    tracing::debug!(
                        target: "video",
                        wait_ms = wait.as_millis() as u64,
                        "decode: кадровая очередь была полна (рендер отстаёт)"
                    );
                }
                return true;
            }
            Err(crossbeam_channel::TrySendError::Full(m)) => {
                msg = m;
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
    seek_us: Arc<AtomicU64>,
    ready_tx: Sender<Result<SessionInit, String>>,
    error_tx: Sender<String>,
    frame_tx: Sender<FrameMsg>,
    video_pkt_tx: Sender<PacketMsg>,
    video_pkt_rx: Receiver<PacketMsg>,
    sub_tx: Sender<SubEvent>,
    sub_rx: Receiver<SubEvent>,
    serial: Arc<AtomicU64>,
    eof: Arc<AtomicU64>,
    quit: Arc<AtomicBool>,
    hw_flag: Arc<AtomicBool>,
    opts: VideoOpenOptions,
) {
    // ---- Открытие: строго в этом потоке (UI-поток не читает диск) ----
    let blocked_video = Arc::new(AtomicU64::new(u64::MAX));
    let interrupt = Arc::new(ffi::IoInterrupt {
        quit: Arc::clone(&quit),
        requested: Arc::clone(&serial),
        reading: AtomicU64::new(0),
    });
    let opened = (|| -> Result<(ffi::AvFormat, ffi::AvCodecCtx, SessionParts), String> {
        crate::prof::mark_once("video: stream open started");
        let source_version = crate::files::FileVersion::read(path).ok();
        let mut fmt = ffi::AvFormat::open_with_interrupt(path, Some(Arc::clone(&interrupt)))
            .map_err(|e| e.to_string())?;
        crate::prof::mark_once("video: stream probe complete");
        let video_index = fmt
            .best_stream(av::AVMediaType::AVMEDIA_TYPE_VIDEO)
            .map_err(|e| e.to_string())?;

        // Аудио: предпочтительная дорожка или лучшая.
        let audio_index = match opts.audio_pref {
            Some(Some(i)) if i < fmt.nb_streams() && stream_is_audio(&fmt, i) => Some(i),
            Some(Some(_)) => return Err("Нет такой аудиодорожки".to_owned()),
            Some(None) => None,
            None => fmt.best_stream(av::AVMediaType::AVMEDIA_TYPE_AUDIO).ok(),
        };

        // Списки дорожек и вшитые шрифты (attachments).
        let streams = enumerate_streams(&fmt);
        let fonts = extract_attachments(&mut fmt);

        // Внешние субтитры рядом с видео (читаются здесь — рабочем потоке).
        let external_names = sidecar_names(path);

        // Дорожка субтитров: явный выбор / лучшая (pref ASS/SSA) / нет.
        let sub_index = match opts.sub_pref {
            Some(None) => None,
            Some(Some(i)) => streams
                .subs
                .iter()
                .find(|s| s.index == i && supported_subtitle(&s.codec))
                .map(|s| s.index),
            None => best_sub_stream(&streams).map(|s| s.index),
        };

        // Never join an arbitrary preference to the directory. Revalidate it
        // against the fresh bounded listing, even when replacing a session.
        let external = if let Some(name) = &opts.external_pref {
            if !external_names.contains(name) {
                return Err("Внешние субтитры недоступны".into());
            }
            Some(read_sidecar(path, name).ok_or("Не удалось прочитать субтитры")?)
        } else if opts.sub_pref.is_none() && sub_index.is_none() {
            external_names
                .first()
                .and_then(|name| read_sidecar(path, name))
        } else {
            None
        };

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
            let rotation = if !sd.is_null()
                && !(*sd).data.is_null()
                && (*sd).size >= std::mem::size_of::<[i32; 9]>()
            {
                let matrix = (*sd).data.cast::<[i32; 9]>().read_unaligned();
                av::av_display_rotation_get(matrix.as_ptr())
            } else {
                0.0
            };
            (tb, st, fr, sar, rotation)
        };

        // The same signed timeline origin applies to all selected streams.
        let base_us = if start_time != AV_NOPTS_VALUE {
            unsafe { av::av_rescale_q(start_time, time_base, AV_US) }
        } else {
            0
        };
        if quit.load(Ordering::Acquire) {
            return Err("открытие отменено".into());
        }
        // Видео-декодер: аппаратный с бесшовным откатом или программный.
        // SAFETY: копия параметров валидного потока для возможного отката.
        let mut video_params =
            unsafe { ffi::AvCodecParams::copy_from_stream((*video_stream).codecpar) }
                .map_err(|e| e.to_string())?;
        // SAFETY: video_params is the owned copy taken above.
        let system_decoder =
            hwaccel::system_decoder(unsafe { (*video_params.as_mut_ptr()).codec_id }).is_some();
        let (video_codec, hw_active) = if system_decoder {
            crate::prof::mark_once("video: system codec open started");
            let codec = ffi::AvCodecCtx::open_decoder(video_stream).map_err(|e| e.to_string())?;
            crate::prof::mark_once("video: system codec open complete");
            (codec, false)
        } else if opts.hwaccel {
            crate::prof::mark_once("video: device open started");
            let result = hwaccel::open_decoder(&mut video_params, time_base, &quit)
                .map_err(|e| e.to_string())?;
            crate::prof::mark_once("video: device open or software fallback complete");
            result
        } else {
            crate::prof::mark_once("video: software codec open started");
            let codec = ffi::AvCodecCtx::open_decoder(video_stream).map_err(|e| e.to_string())?;
            crate::prof::mark_once("video: software codec open complete");
            (codec, false)
        };

        // Декодер субтитров выбранный текстовой дорожки (PGS/DVB — битмапные,
        // libass их не отображает — пропускаем).
        let sub_codec = sub_index
            .filter(|i| {
                // SAFETY: индекс валиден.
                let codec_id = unsafe { (*(*fmt.stream(*i)).codecpar).codec_id };
                matches!(
                    codec_id,
                    av::AVCodecID::AV_CODEC_ID_ASS
                        | av::AVCodecID::AV_CODEC_ID_SSA
                        | av::AVCodecID::AV_CODEC_ID_SUBRIP
                        | av::AVCodecID::AV_CODEC_ID_TEXT
                        | av::AVCodecID::AV_CODEC_ID_MOV_TEXT
                )
            })
            .map(|i| -> Result<(ffi::AvCodecCtx, av::AVRational), String> {
                // SAFETY: индекс валиден.
                let stream = unsafe { fmt.stream(i) };
                let tb = unsafe { (*stream).time_base };
                let codec = ffi::AvCodecCtx::open_decoder(stream).map_err(|e| e.to_string())?;
                Ok((codec, tb))
            })
            .transpose()?;

        // Аудиодекодер + swr -> stereo f32 на частоте устройства.
        let capacity = audio_index.map_or(1, |ai| {
            // SAFETY: ai is the validated audio stream of this open input.
            let par = unsafe { &*(*fmt.stream(ai)).codecpar };
            audio_packet_capacity(
                par.codec_id,
                par.sample_rate,
                par.frame_size,
                system_decoder,
            )
        });
        let (audio_pkt_tx, audio_pkt_rx) = bounded(capacity);
        let audio: Option<AudioStreamInit> = match audio_index {
            Some(ai) => Some({
                // SAFETY: индекс валиден.
                let codec = ffi::AvCodecCtx::open_decoder(unsafe { fmt.stream(ai) })
                    .map_err(|e| e.to_string())?;
                // SAFETY: use the opened decoder's output format, not the demuxer's guess.
                let c = unsafe { &*codec.as_ptr() };
                let sample_rate = c.sample_rate;
                let channels = c.ch_layout.nb_channels;
                let swr = ffi::Swr::to_stereo_f32(
                    &c.ch_layout,
                    c.sample_fmt,
                    sample_rate,
                    output_rate as i32,
                )
                .map_err(|e| e.to_string())?;
                // Имя кодека и теги дорожки (панель «ⓘ»).
                // SAFETY: валидные контекст и метаданные потока.
                let (codec_name, tags) = unsafe {
                    let stream = fmt.stream(ai);
                    let c = &*codec.as_ptr();
                    let name = av::avcodec_get_name(c.codec_id);
                    let codec_name = if name.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(name).to_string_lossy().into_owned()
                    };
                    let meta = (*stream).metadata;
                    let mut tags = Vec::new();
                    for (key, label) in [
                        (b"title\0".as_slice(), "Название"),
                        (b"artist\0", "Исполнитель"),
                        (b"language\0", "Язык"),
                    ] {
                        if let Some(v) = dict_str(meta, key) {
                            tags.push((label.to_string(), v));
                        }
                    }
                    (codec_name, tags)
                };
                AudioStreamInit {
                    base_us,
                    blocked_video: Arc::clone(&blocked_video),
                    pkt_rx: audio_pkt_rx.clone(),
                    codec,
                    swr,
                    sample_rate: u32::try_from(sample_rate).unwrap_or(output_rate),
                    channels: u16::try_from(channels).unwrap_or(2),
                    duration_us: fmt.duration_us(),
                    codec_name,
                    tags,
                }
            }),
            None => None,
        };

        // Метаданные для UI/рендера.
        // SAFETY: video_index валиден.
        let (width, height, par_pix_fmt, par_primaries, par_trc, par_space, par_range, par_chroma) = unsafe {
            let par = (*fmt.stream(video_index)).codecpar;
            (
                (*par).width,
                (*par).height,
                (*par).format,
                (*par).color_primaries,
                (*par).color_trc,
                (*par).color_space,
                (*par).color_range,
                (*par).chroma_location,
            )
        };
        // Профиль/уровень кодека (панель «ⓘ») — из контекста декодера.
        // SAFETY: валидный контекст декодера.
        let (profile_str, level) = unsafe {
            let ctx = &*video_codec.as_ptr();
            let name = av::avcodec_profile_name(ctx.codec_id, ctx.profile);
            let profile = if name.is_null() {
                String::new()
            } else {
                CStr::from_ptr(name).to_string_lossy().into_owned()
            };
            (profile, u32::try_from(ctx.level.max(0)).unwrap_or(0))
        };
        // Глубина цвета первого компонента пиксельного формата.
        let bit_depth = unsafe {
            let depth = crate::render::video_pass::pixfmt_from_int(par_pix_fmt).and_then(|pf| {
                let desc = av::av_pix_fmt_desc_get(pf);
                if desc.is_null() || (*desc).nb_components == 0 {
                    None
                } else {
                    Some((*desc).comp[0].depth)
                }
            });
            depth.and_then(|d| u32::try_from(d).ok()).unwrap_or(0)
        };
        // HDR-метаданные потока: side data codecpar'а (Mastering/CLL).
        let hdr_meta = {
            let has = |kind: av::AVPacketSideDataType| -> bool {
                // SAFETY: чтение side data параметров валидного потока.
                let sd = unsafe {
                    let par = (*fmt.stream(video_index)).codecpar;
                    av::av_packet_side_data_get(
                        (*par).coded_side_data,
                        (*par).nb_coded_side_data,
                        kind,
                    )
                };
                !sd.is_null()
            };
            let (mdm, cll) = (
                has(av::AVPacketSideDataType::AV_PKT_DATA_MASTERING_DISPLAY_METADATA),
                has(av::AVPacketSideDataType::AV_PKT_DATA_CONTENT_LIGHT_LEVEL),
            );
            match (mdm, cll) {
                (true, true) => "Mastering + CLL",
                (true, false) => "Mastering",
                (false, true) => "CLL",
                _ => "нет",
            }
            .to_string()
        };
        let info = VideoInfo {
            video_index,
            origin_us: base_us,
            source_version: source_version.filter(|v| v.verify(path).is_ok()),
            external_name: external.as_ref().map(|sub| sub.name.clone()),
            external_names,
            chapters: read_chapters(&fmt, base_us),
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
            duration_us: fmt.duration_us(),
            fps: if fps.num > 0 && fps.den > 0 {
                f64::from(fps.num) / f64::from(fps.den)
            } else {
                0.0
            },
            has_audio: audio_index.is_some(),
            audio_index,
            sub_index,
            rotation_deg: rotation,
            sar: if sar.num > 0 && sar.den > 0 {
                sar.num as f32 / sar.den as f32
            } else {
                0.0
            },
            hw_active,
            system_decoder,
            container: container_name(&fmt),
            vcodec: {
                // SAFETY: валидный контекст декодера.
                let id = unsafe { (*video_codec.as_ptr()).codec_id };
                codec_id_name(id)
            },
            profile: profile_str,
            level,
            bit_depth,
            hdr_meta,
            pix_fmt: pix_fmt_name(par_pix_fmt),
            bitrate_bps: {
                // SAFETY: чтение поля валидного контейнера.
                let rate = unsafe { (*fmt.as_ptr()).bit_rate };
                (rate > 0).then(|| u64::try_from(rate).unwrap_or(0))
            },
            file_bytes: std::fs::metadata(path).ok().map(|m| m.len()),
            hw_requested: opts.hwaccel,
            // SAFETY: libavutil returns static names or null for unknown enum values.
            matrix: unsafe { color_tag(av::av_color_space_name(par_space)) },
            primaries: unsafe { color_tag(av::av_color_primaries_name(par_primaries)) },
            transfer: unsafe { color_tag(av::av_color_transfer_name(par_trc)) },
            range: unsafe { color_tag(av::av_color_range_name(par_range)) },
            chroma: unsafe { color_tag(av::av_chroma_location_name(par_chroma)) },
        };

        Ok((
            fmt,
            video_codec,
            SessionParts {
                audio_pkt_tx,
                audio_pkt_rx,
                video_index,
                audio_index,
                sub_index,
                sub_codec,
                video_params,
                hw_active,
                streams,
                fonts,
                external,
                time_base,
                base_us,
                info,
                audio,
            },
        ))
    })();

    let (mut fmt, video_codec, parts) = match opened {
        Ok(x) => x,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    // Видео-поток декодирования (с аппаратным переносом/откатом).
    if quit.load(Ordering::Acquire) {
        return;
    }
    let device = match hwaccel::lease_device(&video_codec) {
        Ok(device) => device,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("hardware device reference: {e}")));
            return;
        }
    };
    if let Err(e) = spawn_worker("video-decode", device, {
        let error_tx = error_tx.clone();
        let serial = Arc::clone(&serial);
        let eof = Arc::clone(&eof);
        let quit = Arc::clone(&quit);
        let hw_flag = Arc::clone(&hw_flag);
        move || {
            video_thread(
                video_codec,
                parts.video_params,
                parts.hw_active,
                video_pkt_rx,
                frame_tx,
                error_tx,
                serial,
                eof,
                quit,
                hw_flag,
                parts.time_base,
                parts.base_us,
                #[cfg(test)]
                None,
            )
        }
    }) {
        let _ = ready_tx.send(Err(format!("не удалось запустить видео-поток: {e}")));
        return;
    }

    // Ответ UI-потоку: метаданные + аудио-части (pkt_rx уже внутри).
    let audio_pkt_tx = parts.audio_pkt_tx;
    let audio_pkt_rx = parts.audio_pkt_rx;
    let audio = parts.audio;
    let info = parts.info;
    let streams = parts.streams;
    let fonts = parts.fonts;
    let external = parts.external;
    // Заголовок ASS-дорожки (CodecPrivate) — из параметров кодека потока.
    let sub_extradata = parts.sub_index.and_then(|i| {
        // SAFETY: индекс валиден; чтение extradata валидного потока.
        unsafe {
            let par = (*fmt.stream(i)).codecpar;
            let (size, data) = ((*par).extradata_size, (*par).extradata);
            (size > 0 && !data.is_null())
                .then(|| std::slice::from_raw_parts(data, size as usize).to_vec())
        }
    });
    if ready_tx
        .send(Ok(SessionInit {
            info,
            audio,
            streams,
            fonts,
            external,
            sub_extradata,
            sub_rx,
        }))
        .is_err()
    {
        return;
    }

    // Декодер субтитров (текстовых) выбранный дорожки: пакеты обрабатываются
    // здесь же — лёгкое декодирование текста допустимо в demux-потоке.
    let mut sub_codec = parts.sub_codec;
    // Незавершённое текстовое событие (конец определится стартом следующего).
    let mut pending: Option<(i64, PendingKind)> = None;

    // ---- Цикл демультиплексирования ----
    let mut pkt = ffi::AvPacket::new();
    let mut sub = av::AVSubtitle {
        format: 0,
        start_display_time: 0,
        end_display_time: 0,
        num_rects: 0,
        rects: core::ptr::null_mut(),
        pts: 0,
    };
    let mut fmt_eof = false; // маркер EOF уже отправлен декодерам
    // Диагностика: pts первого видеопакета после перемотки.
    let mut just_seeked = false;
    // Staging видеопакетов при полном канале (развязка с аудио — см. ниже).
    let mut video_staging: VecDeque<OwnedPacket> = VecDeque::new();
    // SAFETY: avformat_open_input selected a demuxer with a static name.
    let demuxer = unsafe { CStr::from_ptr((*(*fmt.as_ptr()).iformat).name) };
    let mut anchors =
        matches!(demuxer.to_bytes(), b"mpeg" | b"mpegts" | b"flv").then(SeekAnchors::default);
    // Never stamp packets read before av_seek_frame with the new generation.
    let mut generation = 0;
    while !quit.load(Ordering::Relaxed) {
        let requested = serial.load(Ordering::Acquire);
        if requested != generation {
            generation = requested;
            interrupt.reading.store(generation, Ordering::Release);
            let us = seek_us.load(Ordering::Relaxed);
            video_staging.clear();
            // Demux is the only sender. All buffered audio still belongs to
            // the old generation, and a paused consumer cannot drain it.
            while audio_pkt_rx.try_recv().is_ok() {}
            pending = None;
            if let Some((codec, _)) = sub_codec.as_mut() {
                // SAFETY: the demux thread exclusively owns this decoder.
                unsafe { av::avcodec_flush_buffers(codec.as_mut_ptr()) };
            }
            fmt_eof = false;
            // Seek по видеопотоку (BACKWARD — до ключевого кадра).
            // SAFETY: контекст/индексы валидны.
            let mut seek_code: core::ffi::c_int;
            unsafe {
                let stream = fmt.stream(parts.video_index);
                let ts = av::av_rescale_q(
                    i64::try_from(us)
                        .unwrap_or(i64::MAX)
                        .saturating_add(parts.base_us),
                    av::AVRational {
                        num: 1,
                        den: 1_000_000,
                    },
                    (*stream).time_base,
                );
                // Only change where decoding begins. The player still
                // selects frames and trims audio at the requested time.
                let seek_ts = anchors.as_ref().map_or(ts, |a| {
                    a.seek_ticks(ts, av::av_rescale_q(1_000_000, AV_US, (*stream).time_base))
                });
                seek_code = av::av_seek_frame(
                    fmt.as_mut_ptr(),
                    parts.video_index as i32,
                    seek_ts,
                    av::AVSEEK_FLAG_BACKWARD,
                );
                if seek_code < 0 {
                    // Фолбэк: seek в единицах AV_TIME_BASE (мкс).
                    seek_code = av::av_seek_frame(
                        fmt.as_mut_ptr(),
                        -1,
                        i64::try_from(us)
                            .unwrap_or(i64::MAX)
                            .saturating_add(parts.base_us),
                        av::AVSEEK_FLAG_BACKWARD,
                    );
                }
            }
            just_seeked = true;
            tracing::debug!(target: "video", pos_us = us, code = seek_code, "demux: перемотка");
            if seek_code < 0 {
                // Never relabel packets from an unknown position as current.
                if generation == serial.load(Ordering::Acquire) {
                    fail_session(
                        &quit,
                        &error_tx,
                        format!("Ошибка перемотки видео (av_seek_frame: {seek_code})"),
                    );
                    return;
                }
                continue;
            }
        }

        if fmt_eof {
            // EOF уже отправлен: ждём команд (seek возобновляет чтение).
            std::thread::park_timeout(Duration::from_millis(10));
            continue;
        }

        // SAFETY: чтение в пустой пакет.
        let code = unsafe { av::av_read_frame(fmt.as_mut_ptr(), pkt.as_mut_ptr()) };
        if generation != serial.load(Ordering::Acquire) || quit.load(Ordering::Acquire) {
            unsafe { av::av_packet_unref(pkt.as_mut_ptr()) };
            continue;
        }
        if code == AVERROR_EAGAIN {
            std::thread::park_timeout(Duration::from_millis(2));
            continue;
        }
        if code < 0 {
            if code != AVERROR_EOF {
                fail_session(
                    &quit,
                    &error_tx,
                    format!("Ошибка чтения видео (av_read_frame: {code})"),
                );
                return;
            }
            // Let the player hand the clock to video before waiting for
            // space in any video queue. Audio packets have no staging.
            send_eof_marker(&audio_pkt_tx, &quit, generation, &serial);
            // Drain in FIFO order, unless a newer seek superseded these packets.
            while let Some(owned) = video_staging.pop_front() {
                if generation != serial.load(Ordering::Acquire) {
                    break;
                }
                route_owned(&video_pkt_tx, owned, &quit, &serial);
            }
            if generation != serial.load(Ordering::Acquire) {
                continue;
            }
            send_eof_marker(&video_pkt_tx, &quit, generation, &serial);
            // Последнее текстовое событие: показать ещё 4 с.
            if let Some((prev_start, kind)) = pending.take() {
                flush_pending(
                    prev_start,
                    kind,
                    prev_start.saturating_add(4_000_000),
                    &sub_tx,
                    generation,
                );
            }
            fmt_eof = true;
            continue;
        }

        // Маршрутизация пакета выбранным потокам (прочие — сбрасываются).
        // ВАЖНО (раз couple двух каналов): полная очередь ВИДЕО не должна
        // блокировать чтение/подачу АУДИО-пакетов (и наоборот) — иначе
        // аудио-декодер осушает кольцо, часы замирают, видео «фризит».
        // Видео при полном канале уходит в staging (чтение продолжается);
        // блокировка — только когда полон и канал, и staging.
        // SAFETY: чтение индекса валидного пакета.
        let idx = unsafe { (*pkt.as_mut_ptr()).stream_index } as usize;
        if idx == parts.video_index {
            if let Some(anchors) = &mut anchors {
                // SAFETY: this thread still owns the successfully read packet.
                let p = unsafe { &*pkt.as_ptr() };
                // In MPEG-PS a key picture may begin inside an earlier
                // packet. Seeking directly to that DTS loses the PES
                // header and timestamp. Keep the preceding addressable key.
                if p.flags & av::AV_PKT_FLAG_KEY != 0 && p.pos >= 0 {
                    anchors.record(p.pts, p.dts);
                }
            }
            if just_seeked {
                just_seeked = false;
                // SAFETY: чтение штампов валидного пакета.
                let (pts, dts, flags) = unsafe {
                    let p = &*pkt.as_ptr();
                    (p.pts, p.dts, p.flags)
                };
                tracing::debug!(
                    target: "video",
                    pts,
                    dts,
                    key = flags & av::AV_PKT_FLAG_KEY != 0,
                    "demux: первый видеопакет после перемотки"
                );
            }
            let owned = OwnedPacket::from_pkt(generation, &mut pkt);
            route_video(
                &video_pkt_tx,
                owned,
                &mut video_staging,
                &quit,
                &serial,
                &blocked_video,
            );
        } else if Some(idx) == parts.audio_index {
            let owned = OwnedPacket::from_pkt(generation, &mut pkt);
            route_owned(&audio_pkt_tx, owned, &quit, &serial);
        } else if Some(idx) == parts.sub_index
            && let Some(sub_ctx) = sub_codec.as_mut()
        {
            // Субтитры декодируются здесь (текстовые кодеки — дёшево);
            // режим Off гейтит только рендер: события продолжают поступать,
            // чтобы включение субтитров «на лету» не давало пропусков.
            // SAFETY: пакет/декодер/переменная sub валидны.
            let got = unsafe {
                let mut got: core::ffi::c_int = 0;
                let code = av::avcodec_decode_subtitle2(
                    sub_ctx.0.as_mut_ptr(),
                    &mut sub,
                    &mut got,
                    pkt.as_mut_ptr(),
                );
                if code >= 0 && got > 0 { 1 } else { 0 }
            };
            if got == 1 {
                // Длительность показа: BlockDuration -> мкс (0 = «до
                // следующего события», отложенный pending).
                let pkt_dur_us = {
                    let (dur, tb) = unsafe {
                        let p = &*pkt.as_ptr();
                        (p.duration, sub_ctx.1)
                    };
                    if dur > 0 {
                        // SAFETY: чистая арифметика libavutil.
                        unsafe {
                            av::av_rescale_q(
                                dur,
                                tb,
                                av::AVRational {
                                    num: 1,
                                    den: 1_000_000,
                                },
                            )
                        }
                    } else {
                        0
                    }
                };
                decode_subtitle(
                    &sub,
                    pkt_dur_us,
                    parts.base_us,
                    &sub_tx,
                    generation,
                    &mut pending,
                );
                // SAFETY: sub освобождается после обработки.
                unsafe { av::avsubtitle_free(&mut sub) };
            }
        }
        // SAFETY: пакет больше никому не передан (take) либо не нужен.
        unsafe { av::av_packet_unref(pkt.as_mut_ptr()) };
    }
}

fn send_eof_marker(tx: &Sender<PacketMsg>, quit: &AtomicBool, generation: u64, serial: &AtomicU64) {
    while !quit.load(Ordering::Relaxed) && generation == serial.load(Ordering::Acquire) {
        match tx.send_timeout(PacketMsg::Eof(generation), Duration::from_millis(2)) {
            Err(crossbeam_channel::SendTimeoutError::Timeout(_)) => continue,
            _ => break,
        }
    }
}

/// Flush staging в канал (столько, сколько помещается; строго FIFO).
fn flush_staging(tx: &Sender<PacketMsg>, staging: &mut VecDeque<OwnedPacket>) {
    while let Some(owned) = staging.pop_front() {
        match tx.try_send(PacketMsg::Data(owned)) {
            Ok(()) => {}
            Err(crossbeam_channel::TrySendError::Full(PacketMsg::Data(owned))) => {
                staging.push_front(owned);
                return;
            }
            Err(crossbeam_channel::TrySendError::Full(PacketMsg::Eof(_)))
            | Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
        }
    }
}

/// Маршрутизация видеопакета с сохранением строгого FIFO.
///
/// Развязка с аудио: полный канал НЕ блокирует чтение файла (пакет уходит
/// в staging, чтение и подача аудио продолжаются). Критично: пока staging
/// непуст, новые пакеты тоже идут в staging — иначе новый пакет
/// проскальзывает в канал мимо staged (слот освобождается декодером
/// АСИНХРОННО между flush и try_send) и декодер получает пакеты не в
/// порядке потока — кадры вне порядка показа («отмотки»).
fn route_video(
    tx: &Sender<PacketMsg>,
    owned: OwnedPacket,
    staging: &mut VecDeque<OwnedPacket>,
    quit: &AtomicBool,
    serial: &AtomicU64,
    blocked_video: &AtomicU64,
) {
    loop {
        if staging.is_empty() {
            match tx.try_send(PacketMsg::Data(owned)) {
                Ok(()) => return,
                Err(crossbeam_channel::TrySendError::Full(PacketMsg::Data(o))) => {
                    staging.push_back(o);
                    return;
                }
                Err(crossbeam_channel::TrySendError::Full(PacketMsg::Eof(_)))
                | Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
            }
        }
        if staging.len() >= VIDEO_STAGING_QUEUE {
            // Staging полон: ждать освобождения, по ходу — flush.
            flush_staging(tx, staging);
            if staging.len() < VIDEO_STAGING_QUEUE {
                continue;
            }
            if quit.load(Ordering::Relaxed) || owned.serial != serial.load(Ordering::Acquire) {
                return; // пакет теряется — конвейер останавливается
            }
            blocked_video.store(owned.serial, Ordering::Release);
            std::thread::park_timeout(Duration::from_millis(2));
            blocked_video.store(u64::MAX, Ordering::Release);
            continue;
        }
        staging.push_back(owned);
        return;
    }
}

/// Отправка пакета в очередь с ожиданием места без вечной блокировки:
/// `try_send` + короткий сон; остановка сессии — по флагу `quit` (не по
/// вычитыванию команд: см. [`send_eof_marker`]). Телеметрия: длительное
/// ожидание места = обратное давление очереди (диагностика фризов).
fn route_owned(
    tx: &Sender<PacketMsg>,
    mut owned: OwnedPacket,
    quit: &AtomicBool,
    serial: &AtomicU64,
) {
    let t0 = Instant::now();
    loop {
        match tx.try_send(PacketMsg::Data(owned)) {
            Ok(()) => {
                let wait = t0.elapsed();
                if wait > Duration::from_millis(10) {
                    tracing::debug!(
                        target: "video",
                        wait_ms = wait.as_millis() as u64,
                        "demux: очередь пакетов была полна (обратное давление)"
                    );
                }
                return;
            }
            Err(crossbeam_channel::TrySendError::Full(p)) => {
                match p {
                    PacketMsg::Data(o) => owned = o,
                    PacketMsg::Eof(_) => return, // не отправляем маркер EOF повторно
                }
                if quit.load(Ordering::Relaxed) || owned.serial != serial.load(Ordering::Acquire) {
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
    audio_pkt_tx: Sender<PacketMsg>,
    audio_pkt_rx: Receiver<PacketMsg>,
    video_index: usize,
    audio_index: Option<usize>,
    sub_index: Option<usize>,
    /// Декодер текстовой дорожки субтитров + её time_base.
    sub_codec: Option<(ffi::AvCodecCtx, av::AVRational)>,
    /// Копия параметров видеопотока (переоткрытие декодера при откате hw).
    video_params: ffi::AvCodecParams,
    hw_active: bool,
    streams: StreamLists,
    fonts: Vec<(String, Vec<u8>)>,
    external: Option<ExternalSub>,
    time_base: av::AVRational,
    base_us: i64,
    info: VideoInfo,
    audio: Option<AudioStreamInit>,
}

/// Является ли поток с данным индексом аудио.
fn stream_is_audio(fmt: &ffi::AvFormat, index: usize) -> bool {
    // SAFETY: index проверен вызывающим (< nb_streams).
    let codec_type = unsafe { (*(*fmt.stream(index)).codecpar).codec_type };
    codec_type == av::AVMediaType::AVMEDIA_TYPE_AUDIO
}

/// Строка из словаря метаданных FFmpeg (None — записи нет).
unsafe fn dict_str(dict: *const av::AVDictionary, key: &[u8]) -> Option<String> {
    unsafe {
        let entry = av::av_dict_get(dict, key.as_ptr().cast(), core::ptr::null(), 0);
        (!entry.is_null()).then(|| {
            CStr::from_ptr((*entry).value)
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// Имя контейнера (AVInputFormat.name — может быть списком «mov,mp4,…»).
fn container_name(fmt: &ffi::AvFormat) -> String {
    // SAFETY: чтение поля валидного контекста demux.
    let name = unsafe {
        let ifmt = (*fmt.as_ptr()).iformat;
        if ifmt.is_null() {
            core::ptr::null()
        } else {
            (*ifmt).name
        }
    };
    if name.is_null() {
        String::new()
    } else {
        // SAFETY: name — NUL-терминированная статическая строка FFmpeg.
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Имя кодека по AVCodecID (пустая строка, если FFmpeg не знает).
fn codec_id_name(id: av::AVCodecID) -> String {
    // SAFETY: avcodec_get_name возвращает статическую строку или null.
    let name = unsafe { av::avcodec_get_name(id) };
    if name.is_null() {
        String::new()
    } else {
        // SAFETY: NUL-терминированная статическая строка FFmpeg.
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Имя пиксельного формата по числовому значению (панель «ⓘ»).
/// Конверсия без transmute: перебор поддержанных рендером значений
/// (`render::video_pass::pixfmt_from_int`); неизвестное — пустая строка.
pub fn pix_fmt_name(fmt: c_int) -> String {
    let Some(pf) = crate::render::video_pass::pixfmt_from_int(fmt) else {
        return String::new();
    };
    // SAFETY: валидный вариант enum; имя — статическая строка FFmpeg.
    let name = unsafe { av::av_get_pix_fmt_name(pf) };
    if name.is_null() {
        String::new()
    } else {
        // SAFETY: NUL-терминированная статическая строка FFmpeg.
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    }
}

/// SAFETY: name must be null or a NUL-terminated libavutil tag name.
unsafe fn color_tag(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: guaranteed by caller.
    match unsafe { CStr::from_ptr(name) }.to_str() {
        Ok("unknown" | "unspecified" | "reserved") | Err(_) => String::new(),
        Ok(value) => value.to_owned(),
    }
}

/// Метаданные потока: заголовок/язык/кодек + аудио-параметры.
unsafe fn stream_meta(fmt: &ffi::AvFormat, index: usize) -> StreamInfo {
    unsafe {
        let stream = fmt.stream(index);
        let par = (*stream).codecpar;
        let title = dict_str((*stream).metadata, b"title\0").unwrap_or_default();
        let language = dict_str((*stream).metadata, b"language\0").unwrap_or_default();
        let codec_name = av::avcodec_get_name((*par).codec_id);
        let codec = if codec_name.is_null() {
            String::new()
        } else {
            CStr::from_ptr(codec_name).to_string_lossy().into_owned()
        };
        // Аудио-параметры (для панели «ⓘ»): частота и число каналов.
        let is_audio = (*par).codec_type == av::AVMediaType::AVMEDIA_TYPE_AUDIO;
        let sample_rate = if is_audio {
            u32::try_from((*par).sample_rate).unwrap_or(0)
        } else {
            0
        };
        let channels = if is_audio {
            u16::try_from((*par).ch_layout.nb_channels).unwrap_or(0)
        } else {
            0
        };
        // FFmpeg owns the layout through codecpar. Copy the description
        // while the stream is live and never display truncated names.
        let mut buf = [0u8; 128];
        let layout = if is_audio && av::av_channel_layout_check(&(*par).ch_layout) == 1 {
            let len = av::av_channel_layout_describe(
                &(*par).ch_layout,
                buf.as_mut_ptr().cast(),
                buf.len(),
            );
            if len > 0 && (len as usize) < buf.len() {
                CStr::from_bytes_until_nul(&buf)
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        StreamInfo {
            layout,
            bitrate_bps: u64::try_from((*par).bit_rate).ok().filter(|n| *n > 0),
            is_default: (*stream).disposition & av::AV_DISPOSITION_DEFAULT != 0,
            is_forced: (*stream).disposition & av::AV_DISPOSITION_FORCED != 0,
            index,
            title,
            language,
            codec,
            sample_rate,
            channels,
        }
    }
}

/// Перечень аудио- и субтитровых дорожек контейнера.
fn enumerate_streams(fmt: &ffi::AvFormat) -> StreamLists {
    let mut lists = StreamLists::default();
    for i in 0..fmt.nb_streams() {
        // SAFETY: индексы < nb_streams.
        let t = unsafe { (*(*fmt.stream(i)).codecpar).codec_type };
        if t == av::AVMediaType::AVMEDIA_TYPE_AUDIO {
            // SAFETY: чтение метаданных валидного потока.
            lists.audio.push(unsafe { stream_meta(fmt, i) });
        } else if t == av::AVMediaType::AVMEDIA_TYPE_SUBTITLE {
            // SAFETY: чтение метаданных валидного потока.
            lists.subs.push(unsafe { stream_meta(fmt, i) });
        }
    }
    lists
}

/// Prefer the container's choices, then ASS/SSA. Bitmap streams are
/// visible in Info but excluded from both automatic and manual selection.
pub fn supported_subtitle(codec: &str) -> bool {
    matches!(codec, "ass" | "ssa" | "subrip" | "text" | "mov_text")
}

fn best_sub_stream(lists: &StreamLists) -> Option<&StreamInfo> {
    lists
        .subs
        .iter()
        .filter(|s| supported_subtitle(&s.codec))
        .min_by_key(|s| {
            (
                !s.is_default,
                !s.is_forced,
                !matches!(s.codec.as_str(), "ass" | "ssa"),
            )
        })
}

/// Вшитые шрифты контейнера: attachments `TTF`/`OTF` читаются пакетами.
/// После сборки пакеты демультиплексора «отматываются» в начало файла.
fn extract_attachments(fmt: &mut ffi::AvFormat) -> Vec<(String, Vec<u8>)> {
    // Имя файла attachment'а из метаданных потока.
    let attachment_name = |fmt: &ffi::AvFormat, index: usize| -> Option<String> {
        // SAFETY: чтение метаданных валидного потока.
        unsafe { dict_str((*fmt.stream(index)).metadata, b"filename\0") }
    };
    // Шрифт ли это: FFmpeg не всегда выставляет codec_id у attachments
    // (mkv-демультиплексор современных версий оставляет AV_CODEC_ID_NONE),
    // поэтому опираемся на mimetype/filename.
    let is_font = |fmt: &ffi::AvFormat, index: usize| -> bool {
        // SAFETY: чтение полей валидного потока.
        unsafe {
            let stream = fmt.stream(index);
            let id = (*(*stream).codecpar).codec_id;
            if matches!(
                id,
                av::AVCodecID::AV_CODEC_ID_TTF | av::AVCodecID::AV_CODEC_ID_OTF
            ) {
                return true;
            }
            let mime = dict_str((*stream).metadata, b"mimetype\0").unwrap_or_default();
            let mime = mime.to_ascii_lowercase();
            if mime.starts_with("font/")
                || mime.contains("truetype")
                || mime.contains("opentype")
                || mime.contains("font-sfnt")
            {
                return true;
            }
            attachment_name(fmt, index).is_some_and(|n| {
                let lower = n.to_ascii_lowercase();
                // ttf/otf + ttc (TrueType Collection — FreeType берёт первый
                // face; libass допускает).
                lower.ends_with(".ttf") || lower.ends_with(".otf") || lower.ends_with(".ttc")
            })
        }
    };
    let mut budget = 32 * 1024 * 1024;
    let font_streams: Vec<(usize, String)> = {
        let mut v = Vec::new();
        for i in 0..fmt.nb_streams() {
            // SAFETY: индексы < nb_streams.
            let t = unsafe { (*(*fmt.stream(i)).codecpar).codec_type };
            if t == av::AVMediaType::AVMEDIA_TYPE_ATTACHMENT && is_font(fmt, i) {
                if v.len() >= 64 {
                    break;
                }
                v.push((
                    i,
                    attachment_name(fmt, i).unwrap_or_else(|| format!("font{i}")),
                ));
            }
        }
        v
    };
    if font_streams.is_empty() {
        return Vec::new();
    }

    // Основной путь (FFmpeg >= 6): данные attachment'а лежат в
    // codecpar->extradata. Фолбэк для старых версий — чтение пакетов вперёд.
    let mut results: Vec<(String, Vec<u8>)> = Vec::new();
    let mut packet_needed: Vec<(usize, String)> = Vec::new();
    for (i, name) in font_streams {
        // SAFETY: чтение extradata валидного потока.
        let extra = unsafe {
            let par = (*fmt.stream(i)).codecpar;
            let (size, data) = ((*par).extradata_size, (*par).extradata);
            if size > budget {
                continue;
            }
            (size > 0 && !data.is_null())
                .then(|| std::slice::from_raw_parts(data, size as usize).to_vec())
        };
        match extra {
            Some(bytes) => {
                budget -= bytes.len() as i32;
                results.push((name, bytes))
            }
            None => packet_needed.push((i, name)),
        }
    }

    if !packet_needed.is_empty() {
        let mut bufs: Vec<(usize, Vec<u8>)> = packet_needed
            .iter()
            .map(|(i, _)| (*i, Vec::new()))
            .collect();
        let mut pkt = ffi::AvPacket::new();
        let mut missing = packet_needed.len();
        let mut scanned = 0u32;
        // Читаем вперёд, пока не соберём все шрифты (обычно в начале MKV);
        // ограничение — страховка от контейнеров с шрифтами в конце.
        while missing > 0 && scanned < 4096 {
            scanned += 1;
            // SAFETY: чтение в пустой пакет.
            let code = unsafe { av::av_read_frame(fmt.as_mut_ptr(), pkt.as_mut_ptr()) };
            if code < 0 {
                break;
            }
            // SAFETY: чтение индекса валидного пакета.
            let idx = unsafe { (*pkt.as_mut_ptr()).stream_index } as usize;
            if let Some(buf) = bufs.iter_mut().find(|(i, _)| *i == idx) {
                // SAFETY: чтение данных валидного пакета.
                let (size, data) = unsafe {
                    let p = &*pkt.as_ptr();
                    (p.size, p.data)
                };
                if size > 0 && size <= budget && !data.is_null() && buf.1.is_empty() {
                    budget -= size;
                    // SAFETY: data указывает на size байт (контракт libavformat).
                    unsafe {
                        buf.1
                            .extend_from_slice(std::slice::from_raw_parts(data, size as usize))
                    };
                    missing -= 1;
                }
            }
            // SAFETY: пакет больше никому не передан.
            unsafe { av::av_packet_unref(pkt.as_mut_ptr()) };
        }
        for (i, name) in packet_needed {
            if let Some((_, bytes)) = bufs.iter_mut().find(|(bi, _)| bi == &i)
                && !bytes.is_empty()
            {
                results.push((name, std::mem::take(bytes)));
            }
        }
        // Часть кластеров могла быть прочитана вперёд — вернуться в начало.
        // SAFETY: контекст валиден.
        unsafe {
            av::av_seek_frame(fmt.as_mut_ptr(), -1, 0, av::AVSEEK_FLAG_BACKWARD);
        }
    }
    results
}

const SIDECAR_BYTES: u64 = 4 * 1024 * 1024;

// Accept exact stems and language tags such as .ru, .eng and .pt-BR.
fn sidecar_rank(stem: &str, name: &str) -> Option<(bool, usize)> {
    let (base, ext) = name.rsplit_once('.')?;
    let rank = ["ass", "ssa", "srt"]
        .iter()
        .position(|v| v.eq_ignore_ascii_case(ext))?;
    let suffix = base.strip_prefix(stem)?;
    if !suffix.is_empty() {
        let tag = suffix.strip_prefix('.')?;
        let (lang, region) = tag
            .split_once('-')
            .map_or((tag, None), |(l, r)| (l, Some(r)));
        if !(2..=3).contains(&lang.len())
            || !lang.bytes().all(|c| c.is_ascii_alphabetic())
            || region.is_some_and(|r| r.len() != 2 || !r.bytes().all(|c| c.is_ascii_alphabetic()))
        {
            return None;
        }
    }
    Some((!suffix.is_empty(), rank))
}

fn sidecar_names(video: &Path) -> Vec<String> {
    let Some(stem) = video.file_stem().and_then(|v| v.to_str()) else {
        return Vec::new();
    };
    let dir = video
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = entries
        .take(1024)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let rank = sidecar_rank(stem, &name)?;
            entry.file_type().ok()?.is_file().then_some((rank, name))
        })
        .collect::<Vec<_>>();
    // Always check exact names, even in directories above the scan limit.
    for ext in ["ass", "ssa", "srt"] {
        let name = format!("{stem}.{ext}");
        if !names.iter().any(|(_, n)| {
            if cfg!(windows) {
                n.eq_ignore_ascii_case(&name)
            } else {
                n == &name
            }
        }) && std::fs::symlink_metadata(dir.join(&name)).is_ok_and(|m| m.is_file())
            && let Some(rank) = sidecar_rank(stem, &name)
        {
            names.push((rank, name));
        }
    }
    names.sort_unstable();
    names.into_iter().take(16).map(|(_, n)| n).collect()
}

fn read_sidecar(video: &Path, name: &str) -> Option<ExternalSub> {
    use std::io::Read;
    let path = video.with_file_name(name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > SIDECAR_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(SIDECAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > SIDECAR_BYTES {
        return None;
    }
    if name.to_ascii_lowercase().ends_with(".srt") {
        let events = subtitles::parse_srt(&String::from_utf8_lossy(&bytes));
        if events.is_empty() {
            return None;
        }
        bytes = subtitles::build_ass_from_events(&events).into_bytes();
    }
    Some(ExternalSub {
        name: name.into(),
        bytes,
    })
}

/// Разбор AVSubtitle в события libass.
///
/// Matroska-блоки ASS не содержат префикса `Dialogue:` и времён (поля
/// `Layer,Style,Name,Margins,Effect,Text`); конец показа в Matroska —
/// старт следующего события. Оба вида прямоугольников (ASS и текстовые)
/// проходят через отложенный pending: конец = старт следующего события.
/// Если демультиплексор отдал уже готовую строку `Dialogue:` (иные
/// контейнеры) — она уходит в libass как есть.
fn decode_subtitle(
    sub: &av::AVSubtitle,
    pkt_dur_us: i64,
    base_us: i64,
    sub_tx: &Sender<SubEvent>,
    serial: u64,
    pending: &mut Option<(i64, PendingKind)>,
) {
    let start_us = if sub.pts != AV_NOPTS_VALUE {
        sub.pts.saturating_sub(base_us)
    } else {
        return;
    };
    if start_us.saturating_add(pkt_dur_us) <= 0 && pkt_dur_us > 0 {
        return;
    }
    let end_us = start_us.saturating_add(pkt_dur_us);
    let start_us = start_us.max(0);

    // Предыдущее событие завершается стартом следующего.
    if let Some((prev_start, kind)) = pending.take() {
        flush_pending(prev_start, kind, start_us, sub_tx, serial);
    }

    let mut ass_parts: Vec<String> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    // SAFETY: обход валидного массива прямоугольников AVSubtitle.
    unsafe {
        for i in 0..sub.num_rects {
            let rect = &*(*sub.rects.add(i as usize));
            match rect.type_ {
                av::AVSubtitleType::SUBTITLE_ASS if !rect.ass.is_null() => {
                    ass_parts.push(CStr::from_ptr(rect.ass).to_string_lossy().into_owned());
                }
                av::AVSubtitleType::SUBTITLE_TEXT if !rect.text.is_null() => {
                    text_parts.push(CStr::from_ptr(rect.text).to_string_lossy().into_owned());
                }
                _ => {} // SUBTITLE_BITMAP (PGS/DVB) не поддерживается libass
            }
        }
    }

    // Готовые строки `Dialogue: ...` (с временами) — сразу.
    let mut direct = Vec::new();
    ass_parts.retain(|line| {
        if line.trim_start().starts_with("Dialogue:") {
            direct.push(line.clone());
            false
        } else {
            true
        }
    });
    for line in direct {
        let _ = sub_tx.try_send(SubEvent { serial, line });
    }

    // Длительность известна (BlockDuration) — отправка немедленно.
    if pkt_dur_us > 0 {
        if !ass_parts.is_empty() {
            send_ass_parts(start_us, end_us, &ass_parts, sub_tx, serial);
        } else if !text_parts.is_empty() {
            let line = srt_to_ass_dialogue(start_us as u64, end_us as u64, &text_parts.join("\n"));
            let _ = sub_tx.try_send(SubEvent { serial, line });
        }
        return;
    }

    // Без длительности: конец определится стартом следующего события (EOF
    // закрывает с запасом в 4 с) — отложенный pending.
    if !ass_parts.is_empty() {
        *pending = Some((start_us, PendingKind::Ass(ass_parts)));
    } else if !text_parts.is_empty() {
        *pending = Some((start_us, PendingKind::Text(text_parts)));
    }
}

/// Отложенное событие: конец показа определится стартом следующего.
enum PendingKind {
    /// Поля ASS-блока без времён (Matroska).
    Ass(Vec<String>),
    /// Простой текст (SRT/MOV_TEXT).
    Text(Vec<String>),
}

/// Отправка завершённого события с реконструкцией `Dialogue:`-строки.
fn flush_pending(
    start_us: i64,
    kind: PendingKind,
    end_us: i64,
    sub_tx: &Sender<SubEvent>,
    serial: u64,
) {
    let end_us = end_us.max(start_us.saturating_add(500_000)); // минимум 0.5 с показа
    match kind {
        PendingKind::Ass(parts) => send_ass_parts(start_us, end_us, &parts, sub_tx, serial),
        PendingKind::Text(lines) => {
            let line = srt_to_ass_dialogue(start_us as u64, end_us as u64, &lines.join("\n"));
            let _ = sub_tx.try_send(SubEvent { serial, line });
        }
    }
}

/// Реконструкция `Dialogue:` из полей блока AVSubtitleRect.ass.
///
/// Dialogue: <Layer>,<Start>,<End>,<Style>,<Name>,<margins>,<Effect>,<Text>.
/// FFmpeg кладёт в rect.ass поля блока с ReadOrder первым полем
/// («Ro,Layer,Style,…»); если второе поле — число (Layer), ReadOrder
/// отбрасывается.
fn send_ass_parts(
    start_us: i64,
    end_us: i64,
    parts: &[String],
    sub_tx: &Sender<SubEvent>,
    serial: u64,
) {
    let ts_start = subtitles::ass_timestamp(start_us as u64);
    let ts_end = subtitles::ass_timestamp(end_us as u64);
    for part in parts {
        let mut split = part.splitn(2, ',');
        let first = split.next().unwrap_or("0").to_string();
        let rest = split.next().unwrap_or("").to_string();
        let rest_first_numeric = rest
            .split(',')
            .next()
            .is_some_and(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()));
        let (layer, fields) = if rest_first_numeric {
            let mut s = rest.splitn(2, ',');
            let l = s.next().unwrap_or("0").to_string();
            (l, s.next().unwrap_or("").to_string())
        } else {
            (first, rest)
        };
        let line = format!("Dialogue: {layer},{ts_start},{ts_end},{fields}");
        let _ = sub_tx.try_send(SubEvent { serial, line });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_selection_respects_boundaries_and_precedence() {
        let rank = |name| sidecar_rank("film.1", name);
        assert!(rank("film.1.srt").unwrap() < rank("film.1.pt-BR.ass").unwrap());
        assert!(rank("film.1.ass").unwrap() < rank("film.1.ssa").unwrap());
        for name in ["film.1.ru.SRT", "film.1.eng.ass"] {
            assert!(rank(name).is_some());
        }
        for name in [
            "film.10.ass",
            "film.1.en.mp4",
            "film.1.1.srt",
            "film.1.other.srt",
            "film.1.en.de.ass",
        ] {
            assert!(rank(name).is_none());
        }
        assert!(!supported_subtitle("hdmv_pgs_subtitle"));
        assert!(supported_subtitle("mov_text"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shutdown_timeout_reports_failure_in_child() {
        const CHILD: &str = "KOMA_TEST_SHUTDOWN_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (_live, pending) = bounded(1);
            let _ = wait_for_shutdown(&pending, Duration::ZERO);
            panic!("timeout returned into normal shutdown");
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "media::video_dec::tests::linux_shutdown_timeout_reports_failure_in_child",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&child.stderr).contains("native worker timeout"));
    }

    #[test]
    fn shutdown_waits_for_unadopted_cli_and_nested_workers() {
        let _workers = fixture_workers();
        let (sent, received) = bounded(1);
        let opener = std::thread::spawn(move || {
            spawn_worker("test-demux", None, move || {
                spawn_worker("test-decode", None, move || sent.send(()).unwrap()).unwrap();
            })?;
            anyhow::bail!("window setup failed")
        });
        finish_workers(Some(opener)).unwrap();
        received.try_recv().expect("decoder joined");
        assert!(WORKERS.lock().unwrap().is_empty());
    }

    #[test]
    fn drained_picture_uses_previous_duration_only_for_missing_pts() {
        let missing = AV_NOPTS_VALUE;
        let mut clock = PresentationTime::default();
        assert_eq!(clock.ticks(missing, missing, 3600), None);
        assert_eq!(clock.ticks(131400, missing, 3600), Some(131400));
        assert_eq!(clock.ticks(missing, missing, 3600), Some(135000));
        // Explicit VFR times, including regressions, remain observable.
        assert_eq!(clock.ticks(132000, 133000, 500), Some(132000));
        assert_eq!(clock.ticks(missing, missing, 0), Some(132500));
        assert_eq!(clock.ticks(missing, missing, 0), Some(132500));
        assert_eq!(clock.ticks(missing, -10, 4), Some(-10));
        assert_eq!(clock.ticks(missing, missing, 5), Some(-6));
    }

    #[test]
    fn seek_uses_only_nearby_preceding_observed_key_packets() {
        let mut anchors = SeekAnchors::default();
        anchors.record(48600, 45000);
        anchors.record(84600, 81000);
        anchors.record(48600, AV_NOPTS_VALUE);
        assert_eq!(anchors.seek_ticks(48600, 90000), 45000);
        assert_eq!(anchors.seek_ticks(84600, 90000), 81000);
        assert_eq!(anchors.seek_ticks(84599, 90000), 45000);
        assert_eq!(anchors.seek_ticks(200000, 90000), 200000);
        for i in 1..100 {
            anchors.record(i * 90000, i * 90000);
        }
        assert_eq!(anchors.0.len(), 32);
        assert_eq!(anchors.seek_ticks(48600, 90000), 45000);
    }

    #[test]
    #[ignore = "KOMA_REPRO_FILE: 25-frame 25 fps MPEG-PS/VOB or FLV fixture"]
    fn koma_short_video_drain_and_rewind() {
        let _workers = fixture_workers();
        let path = std::env::var("KOMA_REPRO_FILE").expect("KOMA_REPRO_FILE");
        let session = VideoSession::open(
            Path::new(&path),
            48_000,
            VideoOpenOptions {
                hwaccel: std::env::var_os("KOMA_DECODER_SW").is_none(),
                audio_pref: Some(None),
                ..Default::default()
            },
        )
        .expect("open fixture");
        for target in [
            None,
            Some(0),
            Some(480_000),
            Some(0),
            Some(800_000),
            Some(0),
        ] {
            if let Some(target) = target {
                session.seek(160_000);
                session.seek(target);
            }
            let serial = session.serial.load(Ordering::Acquire);
            let mut actual = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let msg = session
                    .frame_rx
                    .recv_deadline(deadline)
                    .unwrap_or_else(|e| panic!("{serial}: {e}: {:?}", session.take_error()));
                match msg {
                    FrameMsg::Frame(frame) if frame.serial == serial => actual.push(frame.pts_us),
                    FrameMsg::Eof(s) if s == serial => break,
                    _ => {}
                }
            }
            eprintln!("serial={serial} target={target:?} frames={actual:?}");
            let start = target.unwrap_or(0);
            actual.retain(|&t| t >= start);
            assert_eq!(
                actual,
                (start..1_000_000).step_by(40_000).collect::<Vec<_>>()
            );
            assert!(session.take_error().is_none());
        }
    }

    #[test]
    fn terminal_error_stops_both_workers_and_reports_only_once() {
        let quit = AtomicBool::new(false);
        let (tx, rx) = bounded(1);
        fail_session(&quit, &tx, "av_read_frame".into());
        assert!(quit.load(Ordering::Acquire));
        assert_eq!(rx.try_recv().unwrap(), "av_read_frame");
        fail_session(&quit, &tx, "av_seek_frame".into());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    #[ignore = "KOMA_REPRO_FILE: 15 or 30 s 24 fps video with only 1 s of audio"]
    fn koma_short_audio_tail() {
        let _workers = fixture_workers();
        let path = std::env::var("KOMA_REPRO_FILE").expect("KOMA_REPRO_FILE");
        let mut session = VideoSession::open(
            Path::new(&path),
            48_000,
            VideoOpenOptions {
                hwaccel: std::env::var_os("KOMA_DECODER_SW").is_none(),
                ..Default::default()
            },
        )
        .expect("open fixture");
        let duration = session.info.duration_us.expect("duration");
        assert!(duration >= 14_900_000);
        let mut audio = session.audio_decoder.take().expect("short audio");
        let mut pcm = Vec::new();
        let mut samples = 0u64;
        let mut audio_done = false;
        let mut last_pts = 0;
        let mut frames = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        // Consume one frame ahead of the actual audio cursor. Only after
        // the audio decoder drains can the wall clock advance independently.
        loop {
            assert!(
                Instant::now() < deadline,
                "stalled at {last_pts} us, audio frames {samples}"
            );
            assert_eq!(session.take_error(), None);
            if !audio_done {
                audio_done = matches!(
                    audio.decode_next_packet(&mut pcm).unwrap(),
                    DecodeStatus::Eof
                );
                samples += pcm.len() as u64 / 2;
                if last_pts > samples * 1_000_000 / 48_000 && !audio_done {
                    continue;
                }
            }
            match session
                .frame_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("frame or EOF")
            {
                FrameMsg::Frame(frame) => {
                    assert!(frame.pts_us >= last_pts);
                    last_pts = frame.pts_us;
                    frames += 1;
                }
                FrameMsg::Eof(0) => break,
                FrameMsg::Eof(_) => panic!("unexpected seek"),
            }
        }
        eprintln!("frames={frames} last_pts={last_pts} samples={samples}");
        assert!(audio_done);
        assert!(duration.abs_diff(last_pts) < 100_000);
        assert!(samples >= 44_000);
        if frames > VIDEO_PKT_QUEUE + VIDEO_STAGING_QUEUE + 100 {
            assert!(samples > 96_000, "backpressure bridge was not exercised");
        } else {
            assert!(
                samples < 54_000,
                "early audio EOF should not require padding"
            );
        }
    }

    #[test]
    fn preroll_and_delayed_tracks_use_output_samples() {
        assert_eq!(audio_alignment(4_000_000, 7_000_000, 48_000), (144_000, 0));
        assert_eq!(audio_alignment(-20_000, 0, 44_100), (882, 0));
        assert_eq!(audio_alignment(250_000, 0, 48_000), (0, 12_000));
        assert_eq!(audio_alignment(1500, 1500, 44_100), (0, 0));
    }

    #[test]
    fn paused_preroll_fits_short_packets_and_bounds_untrusted_metadata() {
        use av::AVCodecID::{AV_CODEC_ID_AAC, AV_CODEC_ID_OPUS};
        let opus = audio_packet_capacity(AV_CODEC_ID_OPUS, 48000, 960, false);
        assert!(opus * 2500 > 2_000_000);
        assert_eq!(opus, 1200);
        let system = audio_packet_capacity(AV_CODEC_ID_OPUS, 48000, 960, true);
        assert_eq!(system, 2000);
        assert!(system * 2500 >= 2_000_000 + 32 * 1_000_000 / 24);
        assert_eq!(
            audio_packet_capacity(AV_CODEC_ID_AAC, i32::MAX, 1, true),
            system
        );
        assert_eq!(
            audio_packet_capacity(AV_CODEC_ID_AAC, 48000, 1024, false),
            AUDIO_PKT_QUEUE
        );
        assert_eq!(
            audio_packet_capacity(AV_CODEC_ID_AAC, 0, 0, false),
            AUDIO_PKT_QUEUE
        );
        assert_eq!(
            audio_packet_capacity(AV_CODEC_ID_AAC, i32::MAX, 1, false),
            1200
        );
    }

    #[test]
    fn subtitles_carry_demux_generation_through_pending_and_eof() {
        let (tx, rx) = bounded(2);
        flush_pending(0, PendingKind::Text(vec!["old".into()]), 2_000_000, &tx, 7);
        flush_pending(
            0,
            PendingKind::Ass(vec!["0,0,Default,,0,0,0,,new".into()]),
            3_000_000,
            &tx,
            8,
        );
        let events: Vec<_> = rx.try_iter().filter(|event| event.serial == 8).collect();
        assert_eq!(events.len(), 1);
        assert!(events[0].line.ends_with("new"));
    }

    #[test]
    fn ten_transfer_failures_replay_one_gop_in_software_without_a_gpu() {
        check_transfer_recovery(0);
    }

    #[test]
    fn device_loss_at_eof_replays_only_the_missing_tail() {
        // Eight frames already published, four failures before EOF.
        check_transfer_recovery(8 * 40_000);
    }

    fn check_transfer_recovery(loss_at_us: u64) {
        let _workers = fixture_workers();
        ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mut bytes = b"YUV4MPEG2 W16 H16 F25:1 Ip A1:1 C420jpeg\n".to_vec();
        for i in 0..12 {
            bytes.extend_from_slice(b"FRAME\n");
            bytes.extend_from_slice(&[i; 384]);
        }
        let path = std::env::temp_dir().join(format!(
            "koma-transfer-{}-{loss_at_us}.y4m",
            std::process::id()
        ));
        std::fs::File::create_new(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, &bytes))
            .expect("fixture");
        let mut fmt = ffi::AvFormat::open(&path).expect("Y4M");
        let index = fmt
            .best_stream(av::AVMediaType::AVMEDIA_TYPE_VIDEO)
            .unwrap();
        // SAFETY: the selected video stream belongs to the live format.
        let stream = unsafe { fmt.stream(index) };
        let tb = unsafe { (*stream).time_base };
        let mut params =
            unsafe { ffi::AvCodecParams::copy_from_stream((*stream).codecpar) }.unwrap();
        // Rawvideo has no device configuration. Open must fall back to SW.
        let (decoder, configured) =
            hwaccel::open_decoder(&mut params, tb, &AtomicBool::new(false)).unwrap();
        assert!(!configured);
        let (packets, input) = bounded(13);
        for i in 0..12 {
            let mut pkt = ffi::AvPacket::new();
            // SAFETY: read into an empty packet, then mark only the first
            // as a recovery point to simulate a single long GOP.
            unsafe {
                assert!(av::av_read_frame(fmt.as_mut_ptr(), pkt.as_mut_ptr()) >= 0);
                (*pkt.as_mut_ptr()).flags = if i == 0 { av::AV_PKT_FLAG_KEY } else { 0 };
            }
            packets
                .send(PacketMsg::Data(OwnedPacket { serial: 0, pkt }))
                .unwrap();
        }
        drop(fmt);
        std::fs::remove_file(path).unwrap();
        packets.send(PacketMsg::Eof(0)).unwrap();
        drop(packets);
        let (output, frames) = bounded(32);
        let active = Arc::new(AtomicBool::new(true));
        video_thread(
            decoder,
            params,
            true,
            input,
            output,
            bounded(1).0,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(u64::MAX)),
            Arc::new(AtomicBool::new(false)),
            active.clone(),
            tb,
            0,
            Some(loss_at_us),
        );
        assert!(!active.load(Ordering::Acquire));
        for i in 0..12 {
            let FrameMsg::Frame(frame) = frames.try_recv().expect("replayed frame") else {
                panic!("premature EOF")
            };
            assert!(frame.pool_slot.is_none());
            assert_eq!(frame.pts_us, i * 40_000);
            assert_eq!(unsafe { *(*frame.frame.as_ptr()).data[0] }, i as u8);
        }
        assert!(matches!(frames.try_recv(), Ok(FrameMsg::Eof(0))));
        assert!(frames.is_empty());
    }

    #[test]
    fn eof_send_stops_when_frame_queue_is_full() {
        let (tx, _rx) = bounded(1);
        assert!(send_frame(
            &tx,
            FrameMsg::Eof(0),
            &AtomicBool::new(false),
            &AtomicU64::new(0)
        ));
        assert!(!send_frame(
            &tx,
            FrameMsg::Eof(0),
            &AtomicBool::new(true),
            &AtomicU64::new(0)
        ));
    }

    #[test]
    #[ignore = "KOMA_REPRO_FILE: H.264 with 2.5 ms Opus packets"]
    fn koma_paused_short_packets() {
        let _workers = fixture_workers();
        let path = std::env::var("KOMA_REPRO_FILE").expect("KOMA_REPRO_FILE");
        let mut session = VideoSession::open(
            Path::new(&path),
            48_000,
            VideoOpenOptions {
                hwaccel: std::env::var_os("KOMA_DECODER_SW").is_none(),
                ..Default::default()
            },
        )
        .expect("open fixture");
        let mut audio = session.audio_decoder.take().expect("Opus audio");
        let target = 7_000_000;
        session.set_delays_ms((2000, 0));
        session.seek(target);
        audio.seek(target).unwrap();
        let generation = session.serial.load(Ordering::Acquire);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut pcm = Vec::new();
        let mut buffered = 0;
        loop {
            assert!(Instant::now() < deadline, "paused seek blocked on audio");
            // A half-second output ring at 0.25x holds only 125 ms of media.
            if buffered < 6000 {
                audio.decode_next_packet(&mut pcm).unwrap();
                buffered += pcm.len() / 2;
            }
            if let Ok(FrameMsg::Frame(frame)) =
                session.frame_rx.recv_timeout(Duration::from_millis(1))
                && frame.serial == generation
                && frame.pts_us >= target
            {
                assert!(frame.pts_us < target + 50_000);
                break;
            }
        }
    }

    #[test]
    #[ignore = "KOMA_REPRO_FILE: 12 s 24 fps H.264, 48 kHz AAC and SubRip; optional nonzero start"]
    fn koma_seek_generations() {
        let _workers = fixture_workers();
        let path = std::env::var("KOMA_REPRO_FILE").expect("KOMA_REPRO_FILE");
        let mut session = VideoSession::open(
            Path::new(&path),
            48_000,
            VideoOpenOptions {
                hwaccel: std::env::var_os("KOMA_DECODER_SW").is_none(),
                ..Default::default()
            },
        )
        .expect("open fixture");
        let mut audio = session.audio_decoder.take().expect("AAC audio");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.frame_rx.is_full() || !audio.pkt_rx.is_full() {
            assert!(
                Instant::now() < deadline,
                "failed to prefill both paused queues"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        for i in 0..17 {
            session.seek(i * 125_000);
        }
        let mut pcm = Vec::new();
        for (target, delay_ms) in [
            (7_000_000, 0),
            (2_500_000, 0),
            (11_500_000, 0),
            (7_000_000, 250),
            (7_000_000, -250),
        ] {
            session.set_delays_ms((delay_ms, 0));
            session.seek(target);
            audio.seek(target).unwrap();
            let generation = session.serial.load(Ordering::Acquire);
            let mut video_done = false;
            let mut audio_done = false;
            let mut last_pts = None;
            let mut audio_frames = 0u64;
            let mut count = 0usize;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(video_done && audio_done) {
                assert!(
                    Instant::now() < deadline,
                    "generation {generation} failed to drain"
                );
                while let Ok(msg) = session.frame_rx.try_recv() {
                    match msg {
                        FrameMsg::Frame(frame) if frame.serial == generation => {
                            assert!(!video_done);
                            assert!(last_pts.is_none_or(|pts| pts <= frame.pts_us));
                            last_pts = Some(frame.pts_us);
                            count += 1;
                        }
                        FrameMsg::Eof(s) if s == generation => video_done = true,
                        _ => {}
                    }
                }
                if !audio_done {
                    audio_done = matches!(
                        audio.decode_next_packet(&mut pcm).unwrap(),
                        DecodeStatus::Eof
                    );
                    audio_frames += pcm.len() as u64 / 2;
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let last = last_pts.expect("no video");
            let expected = (12_000_000 - target)
                .checked_add_signed(i64::from(delay_ms) * 1000)
                .unwrap();
            let actual = audio_frames * 1_000_000 / 48_000;
            eprintln!(
                "serial={generation} target={target} delay_ms={delay_ms} frames={count} last={last} audio_us={actual}"
            );
            assert!(session.is_ended());
            assert!(last.abs_diff(12_000_000) < 100_000);
            assert!(
                actual.abs_diff(expected) < 80_000,
                "wrong post-seek PCM length"
            );
        }
        let quit = session.quit.clone();
        let frames = session.frame_rx.clone();
        drop(session);
        assert!(quit.load(Ordering::Acquire));
        assert!(matches!(
            frames.recv_timeout(Duration::from_secs(2)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn seek_interrupts_blocked_eof_and_invalidates_old_generation() {
        let (tx, rx) = bounded(1);
        let serial = AtomicU64::new(1);
        let quit = AtomicBool::new(false);
        tx.send(PacketMsg::Eof(0)).unwrap();
        send_eof_marker(&tx, &quit, 0, &serial);
        assert!(matches!(rx.try_recv(), Ok(PacketMsg::Eof(0))));
        send_eof_marker(&tx, &quit, 1, &serial);
        assert!(matches!(rx.try_recv(), Ok(PacketMsg::Eof(1))));
    }

    /// scripts/color_fixture.py: ровно 48 кадров с известными тегами.
    /// В обычной сборке без KOMA_DECODER_SW требуется перенос каждого
    /// кадра. Системный декодер Windows возвращает P010 в памяти CPU.
    #[test]
    #[ignore = "KOMA_REPRO_FILE from scripts/color_fixture.py; KOMA_DECODER_SW=1 or real hardware"]
    fn koma_main10_session() {
        let _workers = fixture_workers();
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let path = std::env::var("KOMA_REPRO_FILE").expect("KOMA_REPRO_FILE");
        let hwaccel = std::env::var_os("KOMA_DECODER_SW").is_none();
        let opts = VideoOpenOptions {
            hwaccel,
            ..Default::default()
        };
        let session = VideoSession::open(Path::new(&path), 48_000, opts).expect("video session");
        assert_eq!(session.info.matrix, "bt709");
        assert_eq!(session.info.primaries, "bt709");
        assert_eq!(session.info.transfer, "iec61966-2-1");
        assert_eq!(session.info.range, "tv");
        assert_eq!(session.info.chroma, "left");
        assert_eq!(session.info.bit_depth, 10);
        assert!(session.info.file_bytes.is_some_and(|size| size > 0));
        let system = hwaccel::system_decoder(av::AVCodecID::AV_CODEC_ID_HEVC).is_some();
        let transferred = hwaccel && !system;
        assert_eq!(session.info.system_decoder, system);
        assert_eq!(session.info.hw_active, transferred);
        let expected = if transferred || system {
            av::AVPixelFormat::AV_PIX_FMT_P010LE
        } else {
            av::AVPixelFormat::AV_PIX_FMT_YUV420P10LE
        };
        let mut count = 0;
        let mut last_pts = None;
        let mut snapshot: Option<ffi::AvFrame> = None;
        while let FrameMsg::Frame(mut frame) = session
            .frame_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("frame or EOF")
        {
            assert_eq!(
                frame.pool_slot.is_some(),
                transferred,
                "transfer on frame {count}"
            );
            assert_eq!(session.hw_flag.load(Ordering::Relaxed), transferred);
            assert!(last_pts.is_none_or(|pts| frame.pts_us > pts));
            last_pts = Some(frame.pts_us);
            // SAFETY: frame удерживает декодированный кадр и его плоскости.
            let f = unsafe { &*frame.frame.as_ptr() };
            assert_eq!((f.width, f.height), (256, 192));
            assert_eq!(f.format, expected as c_int);
            assert_eq!(f.colorspace, av::AVColorSpace::AVCOL_SPC_BT709);
            assert_eq!(f.color_range, av::AVColorRange::AVCOL_RANGE_MPEG);
            assert_eq!(f.color_primaries, av::AVColorPrimaries::AVCOL_PRI_BT709);
            assert_eq!(
                f.color_trc,
                av::AVColorTransferCharacteristic::AVCOL_TRC_IEC61966_2_1
            );
            assert_eq!(f.chroma_location, av::AVChromaLocation::AVCHROMA_LOC_LEFT);
            if let Some(first) = &snapshot {
                if transferred || system {
                    // SAFETY: удерживаем ссылку на первый кадр после возврата слота.
                    assert_ne!(unsafe { (*first.as_ptr()).data[0] }, f.data[0]);
                }
            } else {
                snapshot = Some(
                    unsafe { ffi::AvFrame::ref_from(frame.frame.as_mut_ptr()) }.expect("snapshot"),
                );
            }
            count += 1;
        }
        assert_eq!(count, 48);
        eprintln!(
            "frames={count} hw={transferred} format={expected:?} BT.709 limited sRGB left system={system}"
        );
    }

    /// Минимальный тест декодера: открыть hw (или sw) декодер, подать все
    /// пакеты без pacing'а, проверить монотонность выхода. Изолирует пайп-
    /// лайн от декодера (`KOMA_DECODER_SW=1` — программный декодер).
    #[test]
    #[ignore = "KOMA_REPRO_FILE: timestamped video, optional KOMA_REPRO_FRAMES for exact length"]
    fn koma_decoder_monotonic() {
        let _workers = fixture_workers();
        use crate::media::ffmpeg_lazy::FfmpegRuntime;
        FfmpegRuntime::get().expect("ffmpeg");
        let path =
            std::env::var("KOMA_REPRO_FILE").unwrap_or_else(|_| "/tmp/koma_hevc_test.mp4".into());
        let mut fmt = ffi::AvFormat::open(Path::new(&path)).expect("open");
        let vidx = fmt
            .best_stream(av::AVMediaType::AVMEDIA_TYPE_VIDEO)
            .expect("vstream");
        // SAFETY: индекс валиден.
        let stream = unsafe { fmt.stream(vidx) };
        let tb = unsafe { (*stream).time_base };
        let sw = std::env::var("KOMA_DECODER_SW").is_ok();
        let (mut codec, hw_configured) = if sw {
            let c = ffi::AvCodecCtx::open_decoder(stream).expect("sw decoder");
            (c, false)
        } else {
            // SAFETY: параметры валидного потока.
            let mut params = unsafe { ffi::AvCodecParams::copy_from_stream((*stream).codecpar) }
                .expect("params");
            hwaccel::open_decoder(&mut params, tb, &AtomicBool::new(false)).expect("hw decoder")
        };
        let mut frame = ffi::AvFrame::new();
        let mut pkt = ffi::AvPacket::new();
        let mut frames = 0_u64;
        let mut hardware_frames = 0;
        let mut last_pts = None;
        // Time demux + decode through EOF. Exclude probe, codec construction,
        // hardware download, playback pacing, audio decoding and presentation.
        let start = Instant::now();
        loop {
            // SAFETY: чтение в пустой пакет.
            let code = unsafe { av::av_read_frame(fmt.as_mut_ptr(), pkt.as_mut_ptr()) };
            let draining = code == AVERROR_EOF;
            assert!(draining || code >= 0, "av_read_frame: {code}");
            if !draining && unsafe { (*pkt.as_ptr()).stream_index } as usize != vidx {
                // SAFETY: пакет не выбранному потоку.
                unsafe { av::av_packet_unref(pkt.as_mut_ptr()) };
                continue;
            }
            // SAFETY: пакет валиден, null инициирует дренаж.
            let input = if draining {
                core::ptr::null()
            } else {
                pkt.as_ptr()
            };
            let sent = unsafe { av::avcodec_send_packet(codec.as_mut_ptr(), input) };
            assert_eq!(sent, 0, "avcodec_send_packet: {sent}");
            loop {
                match ffi::receive_frame(codec.as_mut_ptr(), frame.as_mut_ptr()) {
                    ffi::Receive::Frame => {
                        // SAFETY: кадр заполнен декодером.
                        let f = unsafe { &*frame.as_ptr() };
                        let pts = f.best_effort_timestamp;
                        if pts != AV_NOPTS_VALUE {
                            assert!(
                                last_pts.is_none_or(|prev| pts >= prev),
                                "{last_pts:?} -> {pts}"
                            );
                            last_pts = Some(pts);
                        }
                        frames += 1;
                        if hwaccel::is_hw_format(f.format) {
                            hardware_frames += 1;
                        }
                    }
                    ffi::Receive::NeedInput if !draining => break,
                    ffi::Receive::Eof if draining => break,
                    ffi::Receive::Err(code) => panic!("avcodec_receive_frame: {code}"),
                    _ => panic!("unexpected decoder state, draining={draining}"),
                }
            }
            if draining {
                break;
            }
            // SAFETY: пакет выбранному потоку больше не нужен.
            unsafe { av::av_packet_unref(pkt.as_mut_ptr()) };
        }
        let seconds = start.elapsed().as_secs_f64();
        // SAFETY: this test owns the open decoder and has finished draining it.
        let threads = unsafe { (*codec.as_ptr()).thread_count };
        eprintln!(
            "frames={frames} hw_configured={hw_configured} hardware_frames={hardware_frames} threads={threads} seconds={seconds:.6} fps={:.2}",
            frames as f64 / seconds
        );
        if let Ok(expected) = std::env::var("KOMA_REPRO_FRAMES") {
            assert_eq!(frames, expected.parse::<u64>().expect("KOMA_REPRO_FRAMES"));
        }
        assert!(
            frames > 0 && last_pts.is_some(),
            "no timestamped video frames"
        );
    }

    /// Диагностический прогон конвейера без GUI (`cargo test --locked
    /// koma_repro_pipeline -- --ignored --nocapture`): имитирует VideoPass —
    /// буфер показа на 12 кадров, дренаж аудио-декодера. Ошибки libav
    /// ([hevc] ...) идут в stderr напрямую (av_log), телеметрия — в tracing.
    #[test]
    #[ignore]
    fn koma_repro_pipeline() {
        let _workers = fixture_workers();
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let path =
            std::env::var("KOMA_REPRO_FILE").unwrap_or_else(|_| "/tmp/koma_hevc_test.mp4".into());
        let opts = VideoOpenOptions {
            hwaccel: std::env::var_os("KOMA_DECODER_SW").is_none(),
            ..Default::default()
        };
        let mut session = VideoSession::open(Path::new(&path), 48_000, opts).expect("видео-сессия");
        let mut audio = session.audio_decoder.take();
        let mut queue: std::collections::VecDeque<VideoFrame> = Default::default();
        let mut pcm = Vec::new();
        let mut shown = 0u64;
        let mut last_shown_pts = Option::<u64>::None;
        let mut max_gap_us: u64 = 0;
        let mut gaps_over_100ms: u64 = 0;
        let t0 = Instant::now();
        // Реальное время показа: кадры отпускаются по PTS против wall-clock
        // (обратное давление как в реальном воспроизведении, audio-master).
        let mut wall = Instant::now();
        // Перемотка в середину GOP через ~2 с (как клик по таймлайну).
        let mut seek_pending = std::env::var_os("KOMA_REPRO_NOSEEK").is_none()
            && session
                .info
                .duration_us
                .is_none_or(|duration| duration > 7_000_000);
        let mut min_serial = 0;
        let mut drained = false;
        while t0.elapsed() < Duration::from_secs(25) {
            if seek_pending && t0.elapsed() > Duration::from_secs(2) {
                seek_pending = false;
                min_serial = session.serial.load(Ordering::Relaxed) + 1;
                queue.clear();
                drained = false;
                session.seek(7_000_000);
                if let Some(decoder) = &mut audio {
                    decoder.seek(7_000_000).expect("audio seek");
                }
                // Часы перезапускаются с позиции seek'а (как player.seek).
                wall = Instant::now()
                    .checked_sub(Duration::from_secs_f64(7.0))
                    .expect("wall clock");
                // Сброс монотонности показа (как VideoPass.on_seek).
                last_shown_pts = None;
                tracing::info!(target: "video", "koma_repro: seek на 7 с");
            }
            let clock_us = wall.elapsed().as_micros() as u64;
            while queue.front().is_some_and(|f| f.pts_us <= clock_us) {
                let f = queue.pop_front().expect("проверено выше");
                shown += 1;
                if let Some(prev) = last_shown_pts {
                    let gap = f.pts_us.saturating_sub(prev);
                    if gap > max_gap_us {
                        max_gap_us = gap;
                    }
                    if gap > 100_000 {
                        gaps_over_100ms += 1;
                    }
                    assert!(f.pts_us >= prev, "PTS: {prev} -> {}", f.pts_us);
                }
                last_shown_pts = Some(f.pts_us);
                tracing::debug!(target: "repro", n = shown, pts_us = f.pts_us, "pop");
            }
            // Pull: очередь сессии -> буфер показа (LOOKAHEAD, как VideoPass).
            loop {
                if queue.len() >= 12 {
                    break;
                }
                if queue.back().is_some_and(|f| f.pts_us >= clock_us + 250_000) {
                    break;
                }
                match session.frame_rx.try_recv() {
                    Ok(FrameMsg::Frame(f)) => {
                        if f.serial >= min_serial {
                            queue.push_back(f);
                        }
                    }
                    Ok(FrameMsg::Eof(generation)) => {
                        drained = generation == min_serial;
                        break;
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        panic!("video disconnected")
                    }
                }
            }
            // Дренаж аудио (иначе audio-очередь забьёт demux).
            if let Some(a) = audio.as_mut() {
                a.decode_next_packet(&mut pcm).expect("audio decode");
            }
            if drained && queue.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        tracing::info!(
            target: "video",
            shown,
            max_gap_ms = max_gap_us / 1000,
            gaps_over_100ms,
            elapsed = ?t0.elapsed(),
            "koma_repro: прогон завершён (интервалы показа по pts)"
        );
        if session
            .info
            .duration_us
            .is_some_and(|duration| duration < 20_000_000)
        {
            assert!(
                drained && queue.is_empty(),
                "short fixture timed out before EOF"
            );
        }
        assert!(
            shown > 0 && last_shown_pts.is_some(),
            "no frames shown in final generation"
        );
    }
}
