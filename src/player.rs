//! Контроллер плеера: аудио-поток декодирования (Box<dyn AudioDecoder> ->
//! ring buffer), команды и события.
//!
//! Поток декодирования живёт в выделенном потоке (инвариант AGENT.md №3):
//! читает пакеты из декодера и пишет стерео PCM в producer-конец SPSC-кольца
//! с мягким сном, когда буфер полон. seek/замена трека запрашивают осушение
//! кольца через атомарный флаг: RT-колбэк вычитает и выбрасывает содержимое
//! при ближайшем вызове, а поток декодирования дожидается подтверждения
//! перед записью нового PCM — без щелчков.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::audio::clock::AudioClock;
use crate::audio::output::AudioOutput;
use crate::media::audio_dec::{self, AudioDecoder};
use crate::media::video_dec::VideoSession;

/// Команды UI-потока -> потоку декодирования.
pub enum AudioCommand {
    /// Загрузить трек (открыть декодер и начать воспроизведение с 0).
    Load(PathBuf),
    /// Подключить готовый декодер (аудиопоток из видео-контейнера: пакеты
    /// приходят из единого demux-потока, см. `video_dec::ChannelAudioDecoder`).
    LoadExternal(Box<dyn AudioDecoder>),
    Play,
    Pause,
    /// Перемотка, мкс.
    Seek(u64),
    /// Остановить текущий трек (кольцо осушается, пауза).
    Stop,
    Shutdown,
}

impl std::fmt::Debug for AudioCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Декодер не Debug (сырые FFI-хэндлы) — печатаем только вариант.
        let name = match self {
            Self::Load(p) => return write!(f, "Load({p:?})"),
            Self::LoadExternal(_) => "LoadExternal(<decoder>)",
            Self::Play => "Play",
            Self::Pause => "Pause",
            Self::Seek(us) => return write!(f, "Seek({us})"),
            Self::Stop => "Stop",
            Self::Shutdown => "Shutdown",
        };
        f.write_str(name)
    }
}

/// События потока декодирования -> UI-поток.
#[derive(Debug)]
pub enum AudioEvent {
    /// Трек открыт и пошёл в кольцо.
    Started {
        sample_rate: u32,
        channels: u16,
        duration_us: Option<u64>,
        cover: Option<Vec<u8>>,
        /// Характеристики дорожки (кодек/теги/файл) — панель «ⓘ».
        info: audio_dec::TrackInfo,
    },
    /// Трек дослушан до конца (кольцо осушено).
    Ended,
    /// Неисправимая ошибка декодирования.
    Error(String),
}

/// Контроллер аудио. Живёт в UI-потоке; аудиовыход и поток декодирования
/// создаются лениво — при первом треке (изображения вообще не касаются
/// аудиоподсистемы, а FFmpeg не инициализируется: инвариант AGENT.md №2).
/// Видео-сессия (если есть) живёт рядом: аудиопоток из контейнера
/// декодируется тем же потоком декодирования, кадры уходят в VideoPass.
pub struct Player {
    ctrl_tx: Sender<AudioCommand>,
    ctrl_rx: Receiver<AudioCommand>,
    events_tx: Sender<AudioEvent>,
    events_rx: Receiver<AudioEvent>,
    output: Option<AudioOutput>,
    clock: Option<Arc<AudioClock>>,
    /// Флаг осушения кольца, общий с RT-колбэком (осушение подтверждается
    /// сбросом флага; поток декодирования дожидается перед записью).
    clear_flag: Option<Arc<AtomicBool>>,
    /// Счётчик пустых RT-колбэков (кольцо опустело при играющем треке) —
    /// телеметрия недогрузов аудиокольца.
    underruns: Option<Arc<AtomicU64>>,
    worker: Option<JoinHandle<()>>,
    /// Активная видео-сессия (demux + декодеры + очередь кадров).
    video: Option<VideoSession>,
}

impl Player {
    pub fn new() -> Self {
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        Self {
            ctrl_tx,
            ctrl_rx,
            events_tx,
            events_rx,
            output: None,
            clock: None,
            clear_flag: None,
            underruns: None,
            worker: None,
            video: None,
        }
    }

    /// Канал событий (UI-поток опрашивает).
    pub fn events(&self) -> &Receiver<AudioEvent> {
        &self.events_rx
    }

    /// Часы воспроизведения (после первого трека; для диагностики/UI).
    #[allow(dead_code)]
    pub fn clock(&self) -> Option<&Arc<AudioClock>> {
        self.clock.as_ref()
    }

    /// Слышимая позиция трека, мкс (None — аудио ещё не запускалось).
    pub fn position_us(&self) -> Option<u64> {
        self.clock.as_ref().map(|c| c.position_us())
    }

    /// Ленивая инициализация аудиовыхода + запуск потока декодирования.
    fn ensure_output(&mut self) -> anyhow::Result<()> {
        if self.output.is_some() {
            return Ok(());
        }
        let (output, producer) = {
            let t0 = std::time::Instant::now();
            let res = AudioOutput::new();
            crate::prof::mark_once("audio: cpal-поток запущен (AudioOutput::new)");
            tracing::info!(target: "audio", elapsed_ms = t0.elapsed().as_millis() as u64, "аудиовыход инициализирован");
            res?
        };
        let clock = output.clock();
        let clear_flag = output.clear_flag();
        let underruns = output.underruns();
        let worker = {
            let ctrl_rx = self.ctrl_rx.clone();
            let events_tx = self.events_tx.clone();
            let clock = Arc::clone(&clock);
            let clear = Arc::clone(&clear_flag);
            let output_rate = output.sample_rate;
            thread::Builder::new()
                .name("audio-decode".into())
                .spawn(move || decode_worker(ctrl_rx, events_tx, producer, clock, clear, output_rate))?
        };
        self.output = Some(output);
        self.clock = Some(clock);
        self.clear_flag = Some(clear_flag);
        self.underruns = Some(underruns);
        self.worker = Some(worker);
        Ok(())
    }

    /// Счётчик недогрузов аудиокольца (пустые RT-колбэки при играющем треке).
    /// Телеметрия: рост во время видео = конвейер не успевает за аудио.
    pub fn audio_underruns(&self) -> u64 {
        self.underruns
            .as_ref()
            .map_or(0, |u| u.load(Ordering::Relaxed))
    }

    /// Открыть трек и играть с нуля.
    pub fn play(&mut self, path: &Path) -> anyhow::Result<()> {
        self.stop_video();
        self.ensure_output()?;
        if let Some(out) = &self.output {
            out.arm_underruns();
        }
        if let Some(clock) = &self.clock {
            clock.set_position_us(0);
            clock.set_latency_us(0);
            clock.set_paused(false);
        }
        if let Some(flag) = &self.clear_flag {
            flag.store(true, Ordering::Relaxed);
        }
        self.ctrl_tx
            .send(AudioCommand::Load(path.to_path_buf()))
            .map_err(|_| anyhow::anyhow!("поток декодирования не отвечает"))?;
        Ok(())
    }

    /// Открыть видео: единый demux-поток открывает файл, аудиопоток (если
    /// есть) декодируется существующим потоком декодирования в общий
    /// `AudioOutput`/`AudioClock` (audio-master). Возвращает метаданные.
    pub fn play_video(
        &mut self,
        path: &Path,
        opts: crate::media::video_dec::VideoOpenOptions,
    ) -> anyhow::Result<crate::media::video_dec::VideoInfo> {
        self.stop_video();
        self.ensure_output()?;
        if let Some(out) = &self.output {
            out.arm_underruns();
        }
        let output_rate = self.output.as_ref().map_or(48_000, |o| o.sample_rate);
        let mut session = {
            let t0 = std::time::Instant::now();
            let res = VideoSession::open(path, output_rate, opts);
            crate::prof::mark_once("video: VideoSession::open (demux + декодеры)");
            tracing::info!(target: "video", elapsed_ms = t0.elapsed().as_millis() as u64, path = %path.display(), "видео-сессия открыта");
            res?
        };
        let info = session.info.clone();

        // Общий сброс состояния часов/кольца (как в play()), НО часы остаются
        // на паузе: VideoPass снимает гейт после готовности первого видеокадра
        // (render). Если пустить часы сразу, аудио-часы уйдут вперёд, пока
        // декодер раскачивается (B-frames), и первые кадры отбросятся как
        // «опоздавшие» — рывок на старте и после переоткрытия.
        if let Some(clock) = &self.clock {
            clock.set_position_us(0);
            clock.set_latency_us(0);
            clock.set_paused(true);
        }
        if let Some(flag) = &self.clear_flag {
            flag.store(true, Ordering::Relaxed);
        }

        // Аудиопоток из контейнера — в существующий поток декодирования.
        if let Some(decoder) = session.audio_decoder.take() {
            self.ctrl_tx
                .send(AudioCommand::LoadExternal(Box::new(decoder)))
                .map_err(|_| anyhow::anyhow!("поток декодирования не отвечает"))?;
        }
        // Видео без звука: часы ведёт VideoPass (системные Instant-часы),
        // поток декодирования без трека тихо спит. ВАЖНО: команда Stop здесь
        // НЕ отправляется — её обработчик ставит общие часы на паузу.
        self.video = Some(session);
        Ok(info)
    }

    /// Активная видео-сессия (для подключения VideoPass к рендеру).
    pub fn video_session(&self) -> Option<&VideoSession> {
        self.video.as_ref()
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    /// Есть ли аудиопоток в активном видео.
    pub fn video_has_audio(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.info.has_audio)
    }

    /// Конец видео-потока (кадровый EOF; для видео без аудио — сигнал
    /// авто-переключения трека).
    pub fn video_ended(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.is_ended())
    }

    /// Остановить видео-сессию (без события Ended в плеере: сначала Stop
    /// потоку декодирования, чтобы Disconnected канала не сработал как
    /// конец трека).
    pub fn stop_video(&mut self) {
        if self.video.is_none() {
            return;
        }
        let _ = self.ctrl_tx.send(AudioCommand::Stop);
        // Drop VideoSession: команда Stop демультиплексору + join потоков.
        self.video = None;
    }

    /// Перемотка, мкс.
    pub fn seek(&mut self, pos_us: u64) -> anyhow::Result<()> {
        if let Some(clock) = &self.clock {
            clock.set_position_us(pos_us);
        }
        if let Some(flag) = &self.clear_flag {
            flag.store(true, Ordering::Relaxed);
        }
        // Видео: инкремент поколения кадров + seek демультиплексора (аудио
        // перематывается тем же seek'ом — файл открывается один раз).
        if let Some(video) = &self.video {
            video.seek(pos_us);
        }
        self.ctrl_tx
            .send(AudioCommand::Seek(pos_us))
            .map_err(|_| anyhow::anyhow!("поток декодирования не отвечает"))?;
        Ok(())
    }

    /// Возобновить воспроизведение.
    pub fn resume(&mut self) {
        if let Some(clock) = &self.clock {
            clock.set_paused(false);
        }
        let _ = self.ctrl_tx.send(AudioCommand::Play);
    }

    /// Пауза.
    pub fn pause(&mut self) {
        if let Some(clock) = &self.clock {
            clock.set_paused(true);
        }
        let _ = self.ctrl_tx.send(AudioCommand::Pause);
    }

    /// Остановить воспроизведение (декодер выгружается, кольцо осушается,
    /// часы замирают на нуле). Видео-сессия останавливается тоже.
    pub fn stop(&mut self) {
        self.stop_video();
        if self.output.is_none() {
            return; // аудио ещё не запускалось — нечего останавливать
        }
        if let Some(clock) = &self.clock {
            clock.set_paused(true);
            clock.set_position_us(0);
            clock.set_latency_us(0);
        }
        if let Some(flag) = &self.clear_flag {
            flag.store(true, Ordering::Relaxed);
        }
        let _ = self.ctrl_tx.send(AudioCommand::Stop);
    }

    /// Громкость 0..1.
    pub fn set_volume(&self, volume: f32) {
        if let Some(out) = &self.output {
            out.volume().set_volume(volume);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(out) = &self.output {
            out.volume().set_muted(muted);
        }
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.ctrl_tx.send(AudioCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Поток декодирования: пакеты декодера -> стерео PCM в кольцо.
///
/// Осушение кольца (seek/load/stop): UI-поток ставит `clear`-флаг, RT-колбэк
/// вычитает содержимое и сбрасывает флаг; перед записью нового PCM поток
/// дожидается сброса флага — старые данные гарантированно не смешаются с
/// новыми.
fn decode_worker(
    ctrl: Receiver<AudioCommand>,
    events: Sender<AudioEvent>,
    mut producer: rtrb::Producer<f32>,
    clock: Arc<AudioClock>,
    clear: Arc<AtomicBool>,
    output_rate: u32,
) {
    let mut current: Option<Box<dyn AudioDecoder>> = None;
    // Хвост пакета, не поместившийся в кольцо (записывается по индексу).
    let mut pending: Vec<f32> = Vec::new();
    let mut pending_off = 0usize;
    // Переиспользуемый буфер пакета (декодер очищает его сам).
    let mut pcm = Vec::new();
    let mut eof = false;
    let mut ended_sent = false;
    // Ёмкость кольца: slots() пустого буфера == capacity.
    let capacity = producer.slots().max(1);

    // Дождаться подтверждения осушения кольца от RT-колбэка.
    let wait_cleared = |clear: &AtomicBool| {
        while clear.load(Ordering::Relaxed) {
            thread::park_timeout(Duration::from_millis(2));
        }
    };

    loop {
        // Команды: drain всей очереди.
        loop {
            match ctrl.try_recv() {
                Ok(cmd) => match cmd {
                    AudioCommand::Load(path) => {
                        pending.clear();
                        pending_off = 0;
                        eof = false;
                        ended_sent = false;
                        clear.store(true, Ordering::Relaxed);
                        clock.set_position_us(0);
                        wait_cleared(&clear);
                            match audio_dec::open_decoder(&path, output_rate) {
                            Ok(mut dec) => {
                                crate::prof::mark_once("audio: декодер открыт (symphonia / FFmpeg-фолбэк)");
                                let cover = dec.extract_cover_art();
                                events
                                    .send(AudioEvent::Started {
                                        sample_rate: dec.sample_rate(),
                                        channels: dec.channels(),
                                        duration_us: dec.duration_us(),
                                        cover,
                                        info: dec.track_info(),
                                    })
                                    .ok();
                                current = Some(dec);
                            }
                            Err(err) => {
                                current = None;
                                clock.set_paused(true);
                                events.send(AudioEvent::Error(err.to_string())).ok();
                            }
                        }
                    }
                    AudioCommand::LoadExternal(dec) => {
                        // Готовый декодер (аудиопоток из видео-контейнера):
                        // пакеты уже идут из demux-потока видеосессии.
                        pending.clear();
                        pending_off = 0;
                        eof = false;
                        ended_sent = false;
                        clear.store(true, Ordering::Relaxed);
                        clock.set_position_us(0);
                        wait_cleared(&clear);
                        let mut dec = dec;
                        events
                            .send(AudioEvent::Started {
                                sample_rate: dec.sample_rate(),
                                channels: dec.channels(),
                                duration_us: dec.duration_us(),
                                cover: dec.extract_cover_art(),
                                info: dec.track_info(),
                            })
                            .ok();
                        current = Some(dec);
                    }
                    AudioCommand::Play => clock.set_paused(false),
                    AudioCommand::Pause => clock.set_paused(true),
                    AudioCommand::Seek(pos_us) => {
                        pending.clear();
                        pending_off = 0;
                        eof = false;
                        ended_sent = false;
                        clear.store(true, Ordering::Relaxed);
                        clock.set_position_us(pos_us);
                        wait_cleared(&clear);
                        if let Some(dec) = current.as_mut()
                            && let Err(err) = dec.seek(pos_us)
                        {
                            events.send(AudioEvent::Error(err.to_string())).ok();
                        }
                    }
                    AudioCommand::Stop => {
                        current = None;
                        pending.clear();
                        pending_off = 0;
                        eof = false;
                        ended_sent = true;
                        clear.store(true, Ordering::Relaxed);
                        clock.set_paused(true);
                    }
                    AudioCommand::Shutdown => return,
                },
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => return,
            }
        }

        // Декодирование: на паузе не работаем.
        if !clock.is_paused() {
            // Дозаписать хвост прошлого пакета; если не влез — ждём места.
            while pending_off < pending.len() {
                match producer.push(pending[pending_off]) {
                    Ok(()) => pending_off += 1,
                    Err(rtrb::PushError::Full(_)) => break,
                }
            }
            if pending_off == pending.len() {
                pending.clear();
                pending_off = 0;
            }

            // Новые пакеты, пока есть место (и нет недозаписанного хвоста).
            if pending.is_empty() {
                if eof {
                    // Трек дослушан и кольцо осушено RT-колбэком — конец.
                    if producer.slots() == capacity && !ended_sent {
                        ended_sent = true;
                        tracing::debug!(target: "audio", "трек дослушан: кольцо осушено");
                        events.send(AudioEvent::Ended).ok();
                    }
                } else if let Some(dec) = current.as_mut() {
                    match dec.decode_next_packet(&mut pcm) {
                        Ok(audio_dec::DecodeStatus::Progress) => {
                            // Записать сколько влезет, остаток — в pending.
                            let mut idx = 0;
                            while idx < pcm.len() {
                                match producer.push(pcm[idx]) {
                                    Ok(()) => {
                                        idx += 1;
                                            }
                                    Err(rtrb::PushError::Full(_)) => break,
                                }
                            }
                            if idx < pcm.len() {
                                pending.extend_from_slice(&pcm[idx..]);
                                pending_off = 0;
                            }
                            pcm.clear();
                        }
                        Ok(audio_dec::DecodeStatus::Eof) => {
                            eof = true;
                        }
                        Err(err) => {
                            tracing::error!(target: "audio", error = %err, "ошибка декодирования пакета");
                            events.send(AudioEvent::Error(err.to_string())).ok();
                            current = None;
                            clock.set_paused(true);
                        }
                    }
                } else {
                    // Нет трека и не пауза — тихий сон.
                    thread::park_timeout(Duration::from_millis(20));
                    continue;
                }
            }
        }

        // Мягкий сон: кольцо полное или пауза — не крутим CPU впустую.
        thread::park_timeout(Duration::from_millis(2));
    }
}
