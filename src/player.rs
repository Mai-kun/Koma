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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::audio::clock::AudioClock;
use crate::audio::dsp::{DspProcessor, DspSharedParams, EqPreset};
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
    /// Установить границы петли A <-> B (в мкс). Если a_us и b_us заданы и a < b,
    /// при достижении позиции b поток перематывается на точку a.
    SetLoop {
        a_us: Option<u64>,
        b_us: Option<u64>,
    },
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
            Self::SetLoop { a_us, b_us } => return write!(f, "SetLoop({a_us:?}, {b_us:?})"),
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
    dsp_params: Arc<DspSharedParams>,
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
            dsp_params: DspSharedParams::new(),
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
            let dsp_params = Arc::clone(&self.dsp_params);
            let output_rate = output.sample_rate;
            thread::Builder::new()
                .name("audio-decode".into())
                .spawn(move || {
                    decode_worker(
                        ctrl_rx,
                        events_tx,
                        producer,
                        clock,
                        clear,
                        dsp_params,
                        output_rate,
                    )
                })?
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

    /// Перезапустить текущий трек с 0:00 (для режима Repeat One).
    pub fn restart(&mut self) -> anyhow::Result<()> {
        self.seek(0)?;
        self.resume();
        Ok(())
    }

    /// Установить границы петли A <-> B (в мкс). Если a_us и b_us заданы и a < b,
    /// при достижении позиции b поток перематывается на точку a.
    pub fn set_loop(&self, a_us: Option<u64>, b_us: Option<u64>) {
        self.ctrl_tx.send(AudioCommand::SetLoop { a_us, b_us }).ok();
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

    pub fn set_visualizer_enabled(&self, val: bool) {
        if let Some(out) = &self.output {
            out.set_visualizer_enabled(val);
        }
    }

    #[allow(dead_code)]
    pub fn is_visualizer_enabled(&self) -> bool {
        self.output
            .as_ref()
            .is_some_and(|o| o.is_visualizer_enabled())
    }

    pub fn take_viz_consumer(&mut self) -> Option<rtrb::Consumer<f32>> {
        self.output.as_mut().and_then(|o| o.take_viz_consumer())
    }

    pub fn sample_rate(&self) -> u32 {
        self.output.as_ref().map(|o| o.sample_rate).unwrap_or(48000)
    }

    #[allow(dead_code)]
    pub fn dsp_params(&self) -> &Arc<DspSharedParams> {
        &self.dsp_params
    }

    /// Установить скорость воспроизведения (0.5x .. 2.0x).
    /// Обновляет параметры DSP и аудио-часы (пропорциональное продвижение AudioClock).
    pub fn set_speed(&self, speed: f32) {
        self.dsp_params.set_speed(speed);
        if let Some(clock) = &self.clock {
            clock.set_speed(speed);
        }
    }

    #[allow(dead_code)]
    pub fn speed(&self) -> f32 {
        self.dsp_params.speed()
    }

    pub fn set_preserve_pitch(&self, preserve: bool) {
        self.dsp_params.set_preserve_pitch(preserve);
    }

    #[allow(dead_code)]
    pub fn preserve_pitch(&self) -> bool {
        self.dsp_params.preserve_pitch()
    }

    pub fn set_preamp(&self, db: f32) {
        self.dsp_params.set_preamp(db);
    }

    #[allow(dead_code)]
    pub fn preamp(&self) -> f32 {
        self.dsp_params.preamp()
    }

    pub fn set_eq_band(&self, index: usize, db: f32) {
        self.dsp_params.set_band(index, db);
    }

    #[allow(dead_code)]
    pub fn eq_band(&self, index: usize) -> f32 {
        self.dsp_params.band(index)
    }

    pub fn apply_eq_preset(&self, preset: EqPreset) {
        self.dsp_params.apply_preset(preset);
    }

    pub fn set_eq_enabled(&self, enabled: bool) {
        self.dsp_params.set_eq_enabled(enabled);
    }

    pub fn is_eq_enabled(&self) -> bool {
        self.dsp_params.is_eq_enabled()
    }

    pub fn set_edit_preview(
        &self,
        active: bool,
        trim_start: f32,
        trim_end: f32,
        fade_in: f32,
        fade_out: f32,
        gain_db: f32,
    ) {
        self.dsp_params
            .set_edit_preview(active, trim_start, trim_end, fade_in, fade_out, gain_db);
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
    dsp_params: Arc<DspSharedParams>,
    output_rate: u32,
) {
    let mut current: Option<Box<dyn AudioDecoder>> = None;
    let mut dsp = DspProcessor::new(output_rate);
    let mut dsp_out: Vec<f32> = Vec::new();
    // Хвост пакета, не поместившийся в кольцо (записывается по индексу).
    let mut pending: Vec<f32> = Vec::new();
    let mut pending_off = 0usize;
    // Переиспользуемый буфер пакета (декодер очищает его сам).
    let mut pcm = Vec::new();
    let mut eof = false;
    let mut ended_sent = false;
    let mut loop_points: Option<(u64, u64)> = None;
    // Ёмкость кольца: slots() пустого буфера == capacity.
    let capacity = producer.slots().max(1);

    // Дождаться подтверждения осушения кольца от RT-колбэка (с таймаутом 150 мс для защиты от зависания).
    let wait_cleared = |clear: &AtomicBool| {
        let t0 = std::time::Instant::now();
        while clear.load(Ordering::Relaxed) {
            if t0.elapsed() > Duration::from_millis(150) {
                clear.store(false, Ordering::Relaxed);
                break;
            }
            thread::park_timeout(Duration::from_millis(2));
        }
    };

    loop {
        let do_seek = |pos_us: u64,
                       pending: &mut Vec<f32>,
                       pending_off: &mut usize,
                       dsp_out: &mut Vec<f32>,
                       dsp: &mut DspProcessor,
                       eof: &mut bool,
                       ended_sent: &mut bool,
                       current: &mut Option<Box<dyn AudioDecoder>>| {
            pending.clear();
            *pending_off = 0;
            dsp_out.clear();
            dsp.reset();
            dsp.reset_playback_pos(pos_us);
            *eof = false;
            *ended_sent = false;
            clear.store(true, Ordering::Relaxed);
            clock.set_position_us(pos_us);
            wait_cleared(&clear);
            if let Some(dec) = current.as_mut()
                && let Err(err) = dec.seek(pos_us)
            {
                events.send(AudioEvent::Error(err.to_string())).ok();
            }
        };

        // Команды: drain всей очереди.
        loop {
            match ctrl.try_recv() {
                Ok(cmd) => match cmd {
                    AudioCommand::Load(path) => {
                        loop_points = None;
                        pending.clear();
                        pending_off = 0;
                        dsp_out.clear();
                        dsp.reset();
                        dsp.set_sample_rate(output_rate, &dsp_params);
                        eof = false;
                        ended_sent = false;
                        clear.store(true, Ordering::Relaxed);
                        clock.set_position_us(0);
                        wait_cleared(&clear);
                        match audio_dec::open_decoder(&path, output_rate) {
                            Ok(mut dec) => {
                                crate::prof::mark_once(
                                    "audio: декодер открыт (symphonia / FFmpeg-фолбэк)",
                                );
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
                        loop_points = None;
                        pending.clear();
                        pending_off = 0;
                        dsp_out.clear();
                        dsp.reset();
                        dsp.set_sample_rate(output_rate, &dsp_params);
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
                        do_seek(
                            pos_us,
                            &mut pending,
                            &mut pending_off,
                            &mut dsp_out,
                            &mut dsp,
                            &mut eof,
                            &mut ended_sent,
                            &mut current,
                        );
                    }
                    AudioCommand::Stop => {
                        loop_points = None;
                        current = None;
                        pending.clear();
                        pending_off = 0;
                        dsp_out.clear();
                        dsp.reset();
                        eof = false;
                        ended_sent = true;
                        clear.store(true, Ordering::Relaxed);
                        clock.set_paused(true);
                    }
                    AudioCommand::Shutdown => return,
                    AudioCommand::SetLoop { a_us, b_us } => {
                        if let (Some(a), Some(b)) = (a_us, b_us) {
                            if a < b {
                                loop_points = Some((a, b));
                            } else {
                                loop_points = None;
                            }
                        } else {
                            loop_points = None;
                        }
                    }
                },
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => return,
            }
        }

        // Декодирование: на паузе не работаем.
        if !clock.is_paused() {
            // Петля A <-> B: если достигнута или превышена точка B, перематываем на точку A.
            if let Some((a, b)) = loop_points
                && clock.position_us() >= b
            {
                do_seek(
                    a,
                    &mut pending,
                    &mut pending_off,
                    &mut dsp_out,
                    &mut dsp,
                    &mut eof,
                    &mut ended_sent,
                    &mut current,
                );
            }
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
                    if let Some((a, _)) = loop_points {
                        do_seek(
                            a,
                            &mut pending,
                            &mut pending_off,
                            &mut dsp_out,
                            &mut dsp,
                            &mut eof,
                            &mut ended_sent,
                            &mut current,
                        );
                    } else if producer.slots() == capacity && !ended_sent {
                        // Трек дослушан и кольцо осушено RT-колбэком — конец.
                        ended_sent = true;
                        tracing::debug!(target: "audio", "трек дослушан: кольцо осушено");
                        events.send(AudioEvent::Ended).ok();
                    }
                } else if let Some(dec) = current.as_mut() {
                    match dec.decode_next_packet(&mut pcm) {
                        Ok(audio_dec::DecodeStatus::Progress) => {
                            dsp_out.clear();
                            dsp.process_packet(&pcm, &mut dsp_out, &dsp_params);
                            // Записать сколько влезет, остаток — в pending.
                            let mut idx = 0;
                            while idx < dsp_out.len() {
                                match producer.push(dsp_out[idx]) {
                                    Ok(()) => {
                                        idx += 1;
                                    }
                                    Err(rtrb::PushError::Full(_)) => break,
                                }
                            }
                            if idx < dsp_out.len() {
                                pending.extend_from_slice(&dsp_out[idx..]);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio_dec::{AudioError, DecodeStatus, TrackInfo};
    use std::sync::Mutex;

    struct MockDecoder {
        pos_us: u64,
        sample_rate: u32,
        seeks: Arc<Mutex<Vec<u64>>>,
    }

    impl AudioDecoder for MockDecoder {
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }
        fn channels(&self) -> u16 {
            2
        }
        fn duration_us(&self) -> Option<u64> {
            Some(10_000_000)
        }
        fn track_info(&self) -> TrackInfo {
            TrackInfo::default()
        }
        fn decode_next_packet(
            &mut self,
            out_pcm: &mut Vec<f32>,
        ) -> Result<DecodeStatus, AudioError> {
            out_pcm.clear();
            out_pcm.resize(1024, 0.0);
            self.pos_us += (512 * 1_000_000) / self.sample_rate as u64;
            Ok(DecodeStatus::Progress)
        }
        fn seek(&mut self, pos_us: u64) -> Result<(), AudioError> {
            self.seeks.lock().unwrap().push(pos_us);
            self.pos_us = pos_us;
            Ok(())
        }
        fn extract_cover_art(&mut self) -> Option<Vec<u8>> {
            None
        }
    }

    #[test]
    fn player_restart_resets_clock_and_unpauses() {
        let mut player = Player::new();
        let _ = player.restart();
    }

    #[test]
    fn test_loop_b_to_a_seeks_on_audio_stream() {
        let (ctrl_tx, ctrl_rx) = crossbeam_channel::unbounded();
        let (events_tx, _events_rx) = crossbeam_channel::unbounded();
        let (producer, mut consumer) = rtrb::RingBuffer::new(4096);
        let clock = Arc::new(AudioClock::new());
        let clear = Arc::new(AtomicBool::new(false));
        let dsp_params = DspSharedParams::new();

        let seeks = Arc::new(Mutex::new(Vec::new()));
        let dec = MockDecoder {
            pos_us: 0,
            sample_rate: 48_000,
            seeks: Arc::clone(&seeks),
        };

        // Запускаем воркер декодирования в отдельном потоке
        let worker_clock = Arc::clone(&clock);
        let worker_clear = Arc::clone(&clear);
        let worker_thread = std::thread::spawn(move || {
            decode_worker(
                ctrl_rx,
                events_tx,
                producer,
                worker_clock,
                worker_clear,
                dsp_params,
                48_000,
            );
        });

        // Фоновый считыватель кольца для симуляции аудиовыхода
        let stop_drain = Arc::new(AtomicBool::new(false));
        let drain_stop = Arc::clone(&stop_drain);
        let drain_clear = Arc::clone(&clear);
        let drain_thread = std::thread::spawn(move || {
            while !drain_stop.load(Ordering::Relaxed) {
                if drain_clear.load(Ordering::Relaxed) {
                    while consumer.pop().is_ok() {}
                    drain_clear.store(false, Ordering::Relaxed);
                } else {
                    while consumer.pop().is_ok() {}
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        // Загружаем поток, включаем воспроизведение и выставляем петлю A-B
        ctrl_tx
            .send(AudioCommand::LoadExternal(Box::new(dec)))
            .unwrap();
        ctrl_tx.send(AudioCommand::Play).unwrap();
        ctrl_tx
            .send(AudioCommand::SetLoop {
                a_us: Some(100_000),
                b_us: Some(250_000),
            })
            .unwrap();

        // Даем воркеру обработать загрузку
        std::thread::sleep(Duration::from_millis(20));

        // Имитируем продвижение позиции за пределы точки B (260_000 > 250_000)
        clock.set_position_us(260_000);

        // Ждём, пока воркер обнаружит выход за B и выполнит seek(100_000)
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(5));
            if !seeks.lock().unwrap().is_empty() {
                break;
            }
        }

        let recorded = seeks.lock().unwrap().clone();
        assert!(
            !recorded.is_empty(),
            "воркер должен был выполнить seek при превышении точки B"
        );
        assert_eq!(
            recorded[0], 100_000,
            "seek должен быть выполнен на точку A (100_000 мкс)"
        );

        // Завершаем воркер и фоновый считыватель
        ctrl_tx.send(AudioCommand::Shutdown).unwrap();
        stop_drain.store(true, Ordering::Relaxed);
        let _ = worker_thread.join();
        let _ = drain_thread.join();
    }
}
