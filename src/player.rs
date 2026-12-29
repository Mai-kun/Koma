//! Контроллер плеера: аудио-поток декодирования (Box<dyn AudioDecoder> ->
//! ring buffer), команды и события.
//!
//! Поток декодирования живёт в выделенном потоке (инвариант AGENT.md №3):
//! читает пакеты из декодера и пишет стерео PCM в producer-конец SPSC-кольца
//! с мягким сном, когда буфер полон. seek/замена трека запрашивают осушение
//! кольца по номеру поколения: RT-колбэк вычитает и выбрасывает содержимое
//! при ближайшем вызове, а поток декодирования дожидается подтверждения
//! перед записью нового PCM — без щелчков.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::audio::clock::AudioClock;
use crate::audio::dsp::{DspProcessor, DspSharedParams, EqPreset};
use crate::audio::output::{AudioOutput, OutputDevice, OutputFrame};
use crate::media::audio_dec::{self, AudioDecoder};
use crate::media::video_dec::VideoSession;

/// Команды UI-потока -> потоку декодирования.
pub enum AudioCommand {
    /// Загрузить трек (открыть декодер и начать воспроизведение с 0).
    Load(PathBuf),
    /// Подключить готовый декодер (аудиопоток из видео-контейнера: пакеты
    /// приходят из единого demux-потока, см. `video_dec::ChannelAudioDecoder`).
    LoadExternal(Box<dyn AudioDecoder>),
    LoadPreparedMusic(Box<dyn AudioDecoder>),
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
            Self::LoadPreparedMusic(_) => "LoadPreparedMusic(<decoder>)",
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
    OpenFailed(String),
    Error(String),
}

// Each output owns its command and event queues. A retiring decoder can
// neither take new commands nor publish EOF into the replacement session.
struct DecodeWorker {
    ctrl: Sender<(u64, AudioCommand)>,
    events: Receiver<(u64, AudioEvent)>,
    thread: Option<JoinHandle<()>>,
}

impl DecodeWorker {
    fn spawn(
        producer: rtrb::Producer<OutputFrame>,
        clock: Arc<AudioClock>,
        dsp: Arc<DspSharedParams>,
        rate: u32,
    ) -> anyhow::Result<Self> {
        let (ctrl, rx) = crossbeam_channel::unbounded();
        let (tx, events) = crossbeam_channel::unbounded();
        let thread = thread::Builder::new()
            .name("audio-decode".into())
            .spawn(move || decode_worker(rx, tx, producer, clock, dsp, rate))?;
        Ok(Self {
            ctrl,
            events,
            thread: Some(thread),
        })
    }

    fn send(&self, generation: u64, command: AudioCommand) -> anyhow::Result<()> {
        self.ctrl
            .send((generation, command))
            .map_err(|_| anyhow::anyhow!("поток декодирования не отвечает"))?;
        self.wake();
        Ok(())
    }

    fn wake(&self) {
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        let _ = self.send(0, AudioCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct PreparedOutput {
    version: Option<crate::files::FileVersion>,
    output: AudioOutput,
    worker: DecodeWorker,
    track_generation: u64,
    message: String,
}

struct OutputSwitch {
    ready: Receiver<anyhow::Result<PreparedOutput>>,
    retire: Sender<(AudioOutput, DecodeWorker)>,
}

#[derive(Default)]
enum Recovery {
    #[default]
    Ready,
    TriedDefault,
    Offline,
}

fn open_with_fallback<T>(
    id: Option<String>,
    mut open: impl FnMut(Option<String>) -> anyhow::Result<T>,
) -> anyhow::Result<(T, Option<String>)> {
    if let Some(id) = id {
        match open(Some(id)) {
            Ok(device) => return Ok((device, None)),
            Err(error) => {
                let fallback = open(None)
                    .map_err(|other| anyhow::anyhow!("{error}. Выход по умолчанию: {other}"))?;
                return Ok((fallback, Some(error.to_string())));
            }
        }
    }
    Ok((open(None)?, None))
}

impl PreparedOutput {
    fn open(path: &Path, id: Option<String>, dsp: Arc<DspSharedParams>) -> anyhow::Result<Self> {
        let ((output, producer), fallback) = open_with_fallback(id, AudioOutput::open)?;
        let message = match fallback {
            Some(err) => format!("{err}. Выход по умолчанию: {}", output.name),
            None => format!("Аудиовыход: {}", output.name),
        };
        let version = crate::files::FileVersion::read(path).ok();
        let decoder = audio_dec::open_decoder(path, output.sample_rate)?;
        if let Some(expected) = version {
            expected.verify(path)?;
        }
        let clock = output.clock();
        clock.set_paused(true);
        let track_generation = clock.invalidate(0);
        let worker = DecodeWorker::spawn(producer, clock, dsp, output.sample_rate)?;
        worker.send(track_generation, AudioCommand::LoadPreparedMusic(decoder))?;
        Ok(Self {
            version,
            output,
            worker,
            track_generation,
            message,
        })
    }
}

/// Контроллер аудио. Живёт в UI-потоке; аудиовыход и поток декодирования
/// создаются лениво — при первом треке (изображения вообще не касаются
/// аудиоподсистемы, а FFmpeg не инициализируется: инвариант AGENT.md №2).
/// Видео-сессия (если есть) живёт рядом: аудиопоток из контейнера
/// декодируется тем же потоком декодирования, кадры уходят в VideoPass.
pub struct Player {
    output: Option<AudioOutput>,
    preferred_output: Option<String>,
    volume: Cell<f32>,
    muted: Cell<bool>,
    clock: Option<Arc<AudioClock>>,
    /// Metadata belongs to the track, even after an immediate seek.
    track_generation: u64,
    /// Счётчик пустых RT-колбэков (кольцо опустело при играющем треке) —
    /// телеметрия недогрузов аудиокольца.
    underruns: Option<Arc<AtomicU64>>,
    dsp_params: Arc<DspSharedParams>,
    worker: Option<DecodeWorker>,
    music: Option<PathBuf>,
    pub music_version: Option<crate::files::FileVersion>,
    loop_points: Cell<(Option<u64>, Option<u64>)>,
    scan: Option<Receiver<anyhow::Result<Vec<OutputDevice>>>>,
    switch: Option<OutputSwitch>,
    // Keep cancelled native calls in the budget until their threads return.
    scan_slots: Arc<()>,
    switch_slots: Arc<()>,
    recovery: Recovery,
    /// Активная видео-сессия (demux + декодеры + очередь кадров).
    video: Option<VideoSession>,
}

impl Player {
    pub fn new() -> Self {
        Self {
            output: None,
            preferred_output: None,
            volume: Cell::new(1.0),
            muted: Cell::new(false),
            clock: None,
            track_generation: 0,
            underruns: None,
            dsp_params: DspSharedParams::new(),
            worker: None,
            music: None,
            music_version: None,
            loop_points: Cell::new((None, None)),
            scan: None,
            switch: None,
            scan_slots: Arc::new(()),
            switch_slots: Arc::new(()),
            recovery: Recovery::Ready,
            video: None,
        }
    }

    /// Канал событий (UI-поток опрашивает).
    pub fn events(&self) -> impl Iterator<Item = AudioEvent> + '_ {
        self.worker
            .iter()
            .flat_map(|w| w.events.try_iter())
            .filter_map(|(generation, event)| {
                let current = match event {
                    AudioEvent::Started { .. } | AudioEvent::OpenFailed(_) => {
                        generation == self.track_generation
                    }
                    _ => self
                        .clock
                        .as_ref()
                        .is_some_and(|c| c.generation() == generation),
                };
                current.then_some(event)
            })
    }

    fn send(&self, generation: u64, command: AudioCommand) -> anyhow::Result<()> {
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        worker.send(generation, command)
    }

    fn reset_track(&mut self, paused: bool) {
        if let Some(clock) = &self.clock {
            self.track_generation = clock.invalidate(0);
            clock.set_paused(paused);
        }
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

    pub fn at_initial_generation(&self) -> bool {
        self.clock()
            .is_some_and(|c| c.generation() == self.track_generation)
    }

    /// Seed the next lazy open without touching CPAL. Live device changes
    /// still use select_output so the old stream survives a failed switch.
    pub fn configure_output(&mut self, id: Option<String>, volume: f32) {
        self.preferred_output = id;
        self.set_volume(volume);
    }

    fn apply_levels(&self, output: &AudioOutput) {
        let levels = output.volume();
        levels.set_volume(self.volume.get());
        levels.set_muted(self.muted.get());
    }

    /// Ленивая инициализация аудиовыхода + запуск потока декодирования.
    fn ensure_output(&mut self) -> anyhow::Result<()> {
        if self.output_available() {
            return Ok(());
        }
        let ((mut output, producer), fallback) = {
            let t0 = std::time::Instant::now();
            let res = open_with_fallback(self.preferred_output.clone(), AudioOutput::open);
            crate::prof::mark_once("audio: cpal-поток запущен (AudioOutput::new)");
            tracing::info!(target: "audio", elapsed_ms = t0.elapsed().as_millis() as u64, "аудиовыход инициализирован");
            res?
        };
        if let Some(error) = fallback {
            tracing::warn!(target: "audio", %error, "выбранное устройство недоступно, используется выход по умолчанию");
            output.name = format!("Замена по умолчанию: {}", output.name);
        }
        self.apply_levels(&output);
        let clock = output.clock();
        clock.set_speed(self.dsp_params.speed());
        let underruns = output.underruns();
        let worker = DecodeWorker::spawn(
            producer,
            clock.clone(),
            self.dsp_params.clone(),
            output.sample_rate,
        )?;
        self.output = Some(output);
        self.clock = Some(clock);
        self.underruns = Some(underruns);
        self.worker = Some(worker);
        Ok(())
    }

    pub fn refresh_outputs(&mut self) -> anyhow::Result<()> {
        if self.scan.is_none() {
            let slot = Self::reserve_output_worker(&self.scan_slots)?;
            let (tx, rx) = crossbeam_channel::bounded(1);
            thread::Builder::new()
                .name("audio-devices".into())
                .spawn(move || {
                    let _ = tx.send(AudioOutput::devices());
                    drop(slot);
                })?;
            self.scan = Some(rx);
        }
        Ok(())
    }

    pub fn poll_outputs(&mut self) -> Option<anyhow::Result<Vec<OutputDevice>>> {
        let result = match self.scan.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("не удалось получить список устройств")),
        };
        self.scan = None;
        Some(result)
    }

    pub fn output_pending(&self) -> bool {
        self.scan.is_some() || self.switch.is_some()
    }

    pub fn selected_output(&self) -> Option<&str> {
        self.output.as_ref()?.selected_id.as_deref()
    }

    pub fn output_name(&self) -> Option<&str> {
        self.output.as_ref().map(|o| o.name.as_str())
    }

    pub fn output_available(&self) -> bool {
        self.output.as_ref().is_some_and(|o| !o.failed())
    }

    pub fn select_output(&mut self, id: Option<String>) -> anyhow::Result<()> {
        self.start_switch(id.clone())?;
        self.preferred_output = id;
        self.recovery = Recovery::Ready;
        Ok(())
    }

    // The UI is the only producer. Allow a replacement while its predecessor
    // is retiring, even when navigation has discarded the old receiver.
    fn reserve_output_worker(owner: &Arc<()>) -> anyhow::Result<Arc<()>> {
        anyhow::ensure!(
            Arc::strong_count(owner) < 3,
            "дождитесь освобождения аудиоустройства"
        );
        Ok(owner.clone())
    }

    fn start_switch(&mut self, id: Option<String>) -> anyhow::Result<()> {
        anyhow::ensure!(self.switch.is_none(), "дождитесь переключения аудиовыхода");
        let path = self
            .music
            .clone()
            .ok_or_else(|| anyhow::anyhow!("откройте аудиофайл"))?;
        let dsp = self.dsp_params.clone();
        // The private receiver is the request token. Dropping it on
        // navigation or stop leaves the candidate on its opener
        // thread, including CPAL teardown and the decoder join.
        let (tx, ready) = crossbeam_channel::bounded(0);
        let (retire, old) = crossbeam_channel::bounded(1);
        let slot = Self::reserve_output_worker(&self.switch_slots)?;
        thread::Builder::new()
            .name("audio-switch".into())
            .spawn(move || {
                if tx.send(PreparedOutput::open(&path, id, dsp)).is_ok() {
                    drop(old.recv());
                }
                drop(slot);
            })?;
        self.switch = Some(OutputSwitch { ready, retire });
        Ok(())
    }

    pub fn poll_output(&mut self) -> Option<anyhow::Result<String>> {
        self.music.as_ref()?;
        if self.switch.is_none() {
            if self.output_available() || matches!(self.recovery, Recovery::Offline) {
                return None;
            }
            if matches!(self.recovery, Recovery::TriedDefault) {
                self.pause();
                self.recovery = Recovery::Offline;
                return Some(Err(anyhow::anyhow!(
                    "аудиовыход недоступен, выберите устройство"
                )));
            }
            self.recovery = Recovery::TriedDefault;
            if let Err(err) = self.start_switch(None) {
                self.recovery = Recovery::Offline;
                self.pause();
                return Some(Err(err));
            }
            return None;
        }
        let result = match self.switch.as_ref()?.ready.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(_) => Err(anyhow::anyhow!("поток выбора устройства остановлен")),
        };
        let switch = self.switch.take()?;
        let result = result.and_then(|next| self.adopt_output(next, switch.retire));
        if result.is_err() && !self.output_available() {
            self.recovery = Recovery::Offline;
            self.pause();
        }
        Some(result)
    }

    fn adopt_output(
        &mut self,
        next: PreparedOutput,
        retire: Sender<(AudioOutput, DecodeWorker)>,
    ) -> anyhow::Result<String> {
        let PreparedOutput {
            version,
            output,
            worker,
            track_generation,
            message,
        } = next;
        if self.music_version.is_some() && self.music_version != version {
            let _ = retire.send((output, worker));
            anyhow::bail!("Аудиофайл изменился. Откройте его заново");
        }
        if output.failed() {
            let _ = retire.send((output, worker));
            anyhow::bail!("новое устройство аудиовывода недоступно");
        }
        let clock = output.clock();
        clock.set_speed(self.speed());
        self.apply_levels(&output);
        if let Some(previous) = &self.output {
            output.set_visualizer_enabled(previous.is_visualizer_enabled());
        }
        // Sample playback intent now. A seek or pause during device open
        // must supersede the state that was current at request time.
        let paused = self.clock.as_ref().is_none_or(|c| c.is_paused());
        self.pause();
        let pos = self.position_us().unwrap_or(0);
        if pos > 0
            && let Err(err) = worker.send(clock.invalidate(pos), AudioCommand::Seek(pos))
        {
            let _ = retire.send((output, worker));
            if !paused {
                self.resume();
            }
            return Err(err);
        }
        output.arm_underruns();
        self.underruns = Some(output.underruns());
        if let (Some(old), Some(decoder)) =
            (self.output.replace(output), self.worker.replace(worker))
        {
            let _ = retire.send((old, decoder));
        }
        self.track_generation = track_generation;
        self.clock = Some(clock);
        let (a, b) = self.loop_points.get();
        self.set_loop(a, b);
        if !paused {
            self.resume();
        }
        Ok(message)
    }

    /// Счётчик недогрузов аудиокольца (пустые RT-колбэки при играющем треке).
    /// Телеметрия: рост во время видео = конвейер не успевает за аудио.
    pub fn audio_underruns(&self) -> u64 {
        self.underruns
            .as_ref()
            .map_or(0, |u| u.load(Ordering::Relaxed))
    }

    // Invalidate the old queue before changing its gain. Never route this
    // through the manual volume UI action, which can explicitly unmute.
    fn begin_session(&mut self, opening_level: Option<f32>) {
        self.stop();
        if let Some(level) = opening_level {
            self.set_volume(level);
        }
    }

    /// Открыть трек и играть с нуля.
    pub fn play(
        &mut self,
        path: &Path,
        hold_for_resume: bool,
        opening_level: Option<f32>,
    ) -> anyhow::Result<()> {
        self.begin_session(opening_level);
        self.recovery = Recovery::Ready;
        self.music = Some(path.to_path_buf());
        self.loop_points.set((None, None));
        self.ensure_output()?;
        if let Some(out) = &self.output {
            out.arm_underruns();
        }
        self.reset_track(hold_for_resume);
        self.send(
            self.track_generation,
            AudioCommand::Load(path.to_path_buf()),
        )
    }

    /// Открыть видео: единый demux-поток открывает файл, аудиопоток (если
    /// есть) декодируется существующим потоком декодирования в общий
    /// `AudioOutput`/`AudioClock` (audio-master). Возвращает метаданные.
    pub fn play_video(
        &mut self,
        path: &Path,
        opts: crate::media::video_dec::VideoOpenOptions,
        opening_level: Option<f32>,
        early: Option<JoinHandle<anyhow::Result<VideoSession>>>,
    ) -> anyhow::Result<crate::media::video_dec::VideoInfo> {
        self.begin_session(opening_level);
        let t0 = std::time::Instant::now();
        let rate = if early.is_some() {
            48_000
        } else {
            self.sample_rate()
        };
        let mut session = match early {
            Some(handle) => handle
                .join()
                .map_err(|_| anyhow::anyhow!("поток открытия видео аварийно завершился"))??,
            None => VideoSession::open(path, rate, opts.clone())?,
        };
        if session.info.has_audio {
            self.ensure_output()?;
            if self.sample_rate() != rate {
                drop(session);
                session = VideoSession::open(path, self.sample_rate(), opts)?;
            }
            if let Some(out) = &self.output {
                out.arm_underruns();
            }
        } else if self.clock.is_none() {
            let clock = Arc::new(AudioClock::new());
            clock.set_speed(self.dsp_params.speed());
            self.clock = Some(clock);
        }
        crate::prof::mark_once("video: VideoSession::open (demux + декодеры)");
        tracing::info!(target: "video", elapsed_ms = t0.elapsed().as_millis() as u64, path = %path.display(), "видео-сессия открыта");
        self.adopt_video(session)
    }

    /// The caller has either opened for the output rate or disabled audio.
    pub fn adopt_video(
        &mut self,
        mut session: VideoSession,
    ) -> anyhow::Result<crate::media::video_dec::VideoInfo> {
        if let Some(previous) = &self.video {
            session.set_delays_ms(previous.delays_ms());
        }
        // VideoPass releases the pause gate on the first frame.
        self.reset_track(true);
        let info = session.info.clone();

        if let Some(decoder) = session.audio_decoder.take() {
            self.send(
                self.track_generation,
                AudioCommand::LoadExternal(Box::new(decoder)),
            )?;
        } else {
            self.send(self.track_generation, AudioCommand::Stop)?;
        }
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

    /// Перемотка, мкс.
    pub fn seek(&mut self, pos_us: u64) -> anyhow::Result<()> {
        let Some(clock) = &self.clock else {
            return Ok(());
        };
        let generation = clock.invalidate(pos_us);
        if let Some(video) = &self.video {
            video.seek(pos_us);
        }
        self.send(generation, AudioCommand::Seek(pos_us))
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
        self.loop_points.set((a_us, b_us));
        self.send(self.track_generation, AudioCommand::SetLoop { a_us, b_us })
            .ok();
    }

    /// Возобновить воспроизведение.
    pub fn resume(&mut self) {
        if let Some(clock) = &self.clock {
            clock.set_paused(false);
        }
        if let Some(worker) = &self.worker {
            worker.wake();
        }
    }

    /// Пауза.
    pub fn pause(&mut self) {
        if let Some(clock) = &self.clock {
            clock.set_paused(true);
        }
    }

    /// Остановить воспроизведение (декодер выгружается, кольцо осушается,
    /// часы замирают на нуле). Видео-сессия останавливается тоже.
    pub fn stop(&mut self) {
        self.music = None;
        self.music_version = None;
        self.switch = None;
        self.scan = None;
        // Gain and fades preview a single file. They must not leak into
        // another decoder when navigation bypasses the editor's Close button.
        if self.dsp_params.is_edit_preview_active() {
            self.set_edit_preview(false, 0., 0., 0., 0., 0.);
        }
        if self.clock.is_some() {
            self.reset_track(true);
            let _ = self.send(self.track_generation, AudioCommand::Stop);
        }
        self.video = None;
    }

    /// Громкость 0..1.
    pub fn set_volume(&self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        self.volume.set(volume.clamp(0.0, 1.0));
        if let Some(out) = &self.output {
            out.volume().set_volume(self.volume.get());
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume.get()
    }
    pub fn muted(&self) -> bool {
        self.muted.get()
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.set(muted);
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

    /// Установить скорость воспроизведения (0.25x .. 4.0x).
    /// Обновляет параметры DSP и аудио-часы (пропорциональное продвижение AudioClock).
    pub fn set_speed(&self, speed: f32) {
        self.dsp_params.set_speed(speed);
        if let Some(clock) = &self.clock {
            clock.set_speed(speed);
        }
    }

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

    pub fn preview_selection(&self, enabled: bool) {
        self.dsp_params.set_selection_only(enabled);
        if enabled {
            let (start, end, ..) = self.dsp_params.edit_preview_params();
            self.set_loop(Some((start * 1e6) as u64), Some((end * 1e6) as u64));
        } else {
            self.set_loop(None, None);
        }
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
        if self.dsp_params.selection_only() {
            self.preview_selection(active);
        }
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

/// Keep the output in the DSP scratch buffer until every pair is published.
fn publish(
    producer: &mut rtrb::Producer<OutputFrame>,
    pending: &[f32],
    offset: &mut usize,
    speed: f32,
) {
    for &samples in pending[*offset..].as_chunks::<2>().0 {
        if producer.push(OutputFrame { samples, speed }).is_err() {
            break;
        }
        *offset += 2;
    }
}

fn decode_worker(
    ctrl: Receiver<(u64, AudioCommand)>,
    events: Sender<(u64, AudioEvent)>,
    mut producer: rtrb::Producer<OutputFrame>,
    clock: Arc<AudioClock>,
    dsp_params: Arc<DspSharedParams>,
    output_rate: u32,
) {
    let mut current: Option<Box<dyn AudioDecoder>> = None;
    let mut video = false;
    let mut dsp = DspProcessor::new(output_rate);
    let mut pending = Vec::new();
    let mut pending_off = 0;
    let mut pcm = Vec::new();
    let mut eof = false;
    let mut loop_points: Option<(u64, u64)> = None;
    let mut loop_target = None;
    let capacity = producer.slots();
    let mut generation = 0;

    loop {
        while let Ok((id, cmd)) = ctrl.try_recv() {
            match cmd {
                AudioCommand::Shutdown => return,
                AudioCommand::SetLoop { a_us, b_us } => {
                    loop_points = a_us.zip(b_us).filter(|(a, b)| a < b);
                    continue;
                }
                AudioCommand::Seek(_) if id != clock.generation() => continue,
                _ => {}
            }
            generation = id;
            pending.clear();
            pending_off = 0;
            dsp.reset();
            eof = false;
            loop_target = None;
            // No old PCM can be published past this release. The callback
            // drains even while paused, and only the callback acknowledges.
            clock.request_drain(generation);
            if let AudioCommand::Seek(pos) = cmd {
                dsp.reset_playback_pos(pos);
                if let Some(dec) = current.as_mut()
                    && let Err(err) = dec.seek(pos)
                {
                    events
                        .send((generation, AudioEvent::Error(err.to_string())))
                        .ok();
                    eof = true;
                    clock.mark_audio_ended(generation);
                }
                continue;
            }

            loop_points = None;
            current = None;
            video = matches!(cmd, AudioCommand::LoadExternal(_));
            let decoder = match cmd {
                AudioCommand::Load(path) => audio_dec::open_decoder(&path, output_rate),
                AudioCommand::LoadExternal(dec) | AudioCommand::LoadPreparedMusic(dec) => Ok(dec),
                _ => continue,
            };
            match decoder {
                Ok(mut dec) => {
                    crate::prof::mark_once("audio: декодер открыт (symphonia / FFmpeg-фолбэк)");
                    dsp.set_sample_rate(output_rate, &dsp_params);
                    let event = AudioEvent::Started {
                        sample_rate: dec.sample_rate(),
                        channels: dec.channels(),
                        duration_us: dec.duration_us(),
                        cover: dec.extract_cover_art(),
                        info: dec.track_info(),
                    };
                    events.send((generation, event)).ok();
                    current = Some(dec);
                }
                Err(err) => {
                    events
                        .send((generation, AudioEvent::OpenFailed(err.to_string())))
                        .ok();
                }
            }
        }

        // All waits are interruptible by Player::send. A missing CPAL
        // callback cannot authorize writing to an uncleared ring.
        let Some(dec) = current.as_mut() else {
            thread::park();
            continue;
        };
        if generation != clock.generation() || !clock.drained(generation) {
            thread::park_timeout(Duration::from_millis(2));
            continue;
        }
        if let Some(pos) = loop_target.take() {
            clock.finish_loop(generation, pos);
        }
        if clock.audio_ended() {
            thread::park();
            continue;
        }
        let empty = producer.slots() == capacity;
        if let Some((a, b)) = loop_points
            && !clock.is_paused()
            && (clock.position_us() >= b || (eof && empty && pending_off == pending.len()))
        {
            if clock.begin_loop(generation) {
                generation += 1;
                pending.clear();
                pending_off = 0;
                dsp.reset();
                dsp.reset_playback_pos(a);
                eof = false;
                clock.request_drain(generation);
                if let Err(err) = dec.seek(a) {
                    events
                        .send((generation, AudioEvent::Error(err.to_string())))
                        .ok();
                    clock.mark_audio_ended(generation);
                } else {
                    loop_target = Some(a);
                }
            }
            continue;
        }
        if pending_off < pending.len() {
            publish(&mut producer, &pending, &mut pending_off, dsp.speed());
        }
        let full = pending_off < pending.len() || producer.slots() == 0;
        if full || eof {
            if !full && producer.slots() == capacity && !clock.is_paused() {
                clock.mark_audio_ended(generation);
                events.send((generation, AudioEvent::Ended)).ok();
            } else if clock.is_paused() && !video {
                // Music resumes and all commands unpark the worker. Video
                // can also start from the renderer's first-draw gate.
                thread::park();
            } else {
                thread::park_timeout(Duration::from_millis(if clock.is_paused() {
                    20
                } else {
                    2
                }));
            }
            continue;
        }

        // Prebuffer even while the first video frame is gated. Full rings
        // provide backpressure. Do not sleep per packet at high speeds.
        pending.clear();
        pending_off = 0;
        match dec.decode_next_packet(&mut pcm) {
            Ok(audio_dec::DecodeStatus::Progress) => {
                if pcm.is_empty() {
                    thread::park_timeout(Duration::from_millis(2));
                } else {
                    dsp.process_packet(&pcm, &mut pending, &dsp_params);
                }
            }
            Ok(audio_dec::DecodeStatus::Eof) => {
                dsp.finish(&mut pending, &dsp_params);
                eof = true;
            }
            Err(err) => {
                events
                    .send((generation, AudioEvent::Error(err.to_string())))
                    .ok();
                clock.mark_audio_ended(generation);
            }
        }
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
    fn saved_output_is_lazy_and_survives_stop() {
        let mut player = Player::new();
        player.configure_output(Some("device".into()), 0.4);
        player.set_volume(f32::NAN);
        player.set_muted(true);
        player.stop();
        assert_eq!(player.preferred_output.as_deref(), Some("device"));
        assert_eq!(player.volume.get(), 0.4);
        assert!(player.muted.get());
        assert!(!player.output_pending());
        assert!(player.output.is_none() && player.worker.is_none() && player.clock.is_none());
    }

    #[test]
    fn missing_output_tries_the_default_once_and_reports_failure() {
        let mut calls = Vec::new();
        let (device, warning) = open_with_fallback(Some("missing".into()), |id| {
            calls.push(id.clone());
            anyhow::ensure!(id.is_none(), "missing device");
            Ok(44_100)
        })
        .unwrap();
        assert_eq!(calls, [Some("missing".into()), None]);
        assert_eq!(device, 44_100);
        assert_eq!(warning.as_deref(), Some("missing device"));
        let mut count = 0;
        let result: anyhow::Result<((), _)> = open_with_fallback(None, |_| {
            count += 1;
            anyhow::bail!("no default")
        });
        assert!(result.is_err());
        assert_eq!(count, 1);
    }

    #[test]
    fn stop_revokes_device_work_and_failed_recovery_does_not_spin() {
        let mut player = Player::new();
        assert!(player.select_output(None).is_err());
        player.music = Some("old.flac".into());
        let (tx, ready) = crossbeam_channel::bounded(1);
        let (retire, _) = crossbeam_channel::bounded(1);
        player.switch = Some(OutputSwitch { ready, retire });
        assert!(player.output_pending());
        assert!(player.select_output(None).is_err());
        player.stop();
        assert!(!player.output_pending());
        assert!(tx.send(Err(anyhow::anyhow!("obsolete"))).is_err());
        assert!(player.poll_output().is_none());
        player.music = Some("new.flac".into());
        player.clock = Some(Arc::new(AudioClock::new()));
        player.recovery = Recovery::TriedDefault;
        assert!(player.poll_output().unwrap().is_err());
        assert!(player.clock().unwrap().is_paused());
        for _ in 0..10 {
            assert!(player.poll_output().is_none());
            assert!(!player.output_pending());
        }
    }

    #[test]
    fn navigation_cannot_forget_retiring_device_workers() {
        let mut player = Player::new();
        let first = Player::reserve_output_worker(&player.switch_slots).unwrap();
        let _second = Player::reserve_output_worker(&player.switch_slots).unwrap();
        let _scan = Player::reserve_output_worker(&player.scan_slots).unwrap();
        let _other = Player::reserve_output_worker(&player.scan_slots).unwrap();
        player.stop();
        player.music = Some("unopened.flac".into());
        assert!(player.select_output(None).is_err());
        assert!(player.refresh_outputs().is_err());
        assert!(!player.output_pending());
        drop(first);
        assert!(Player::reserve_output_worker(&player.switch_slots).is_ok());
    }

    #[test]
    #[ignore = "requires a CPAL output device"]
    fn music_output_switch_real_device() {
        fn wait<T>(mut poll: impl FnMut() -> Option<anyhow::Result<T>>) -> T {
            let start = std::time::Instant::now();
            loop {
                if let Some(result) = poll() {
                    return result.unwrap();
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(5));
            }
        }
        let mut player = Player::new();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.flac");
        player.configure_output(None, 0.25);
        player.play(&path, false, None).unwrap();
        player.pause();
        assert_eq!(player.output.as_ref().unwrap().volume().volume(), 0.25);
        player.set_volume(0.35);
        player.set_muted(true);
        player.set_speed(1.25);
        player.set_visualizer_enabled(true);
        player.set_loop(Some(10_000), Some(80_000));
        player.refresh_outputs().unwrap();
        let devices = wait(|| player.poll_outputs());
        let selected = devices
            .iter()
            .find(|d| Some(d.name.as_str()) == player.output_name())
            .unwrap();
        eprintln!(
            "{} CPAL devices, selecting {}",
            devices.len(),
            selected.name
        );
        player.select_output(Some(selected.id.clone())).unwrap();
        player.seek(25_000).unwrap();
        eprintln!("{}", wait(|| player.poll_output()));
        assert_eq!(player.selected_output(), Some(selected.id.as_str()));
        assert_eq!(player.position_us(), Some(25_000));
        assert!(player.clock().unwrap().is_paused());
        assert!(player.is_visualizer_enabled());
        assert_eq!(player.loop_points.get(), (Some(10_000), Some(80_000)));
        let volume = player.output.as_ref().unwrap().volume();
        assert_eq!(volume.volume(), 0.35);
        assert!(volume.muted());
        player.select_output(Some("invalid-id".into())).unwrap();
        eprintln!("{}", wait(|| player.poll_output()));
        assert_eq!(player.selected_output(), None);
        assert_eq!(player.position_us(), Some(25_000));
        assert!(player.clock().unwrap().is_paused());
        assert_eq!(player.speed(), 1.25);
        assert!(player.output_available());
        player.set_loop(None, None);
        player.resume();
        wait(|| (player.position_us().unwrap() > 25_000).then_some(Ok(())));
        player.set_edit_preview(true, 0., 1., 0., 0.8, -24.);
        player.play(&path, false, Some(0.5)).unwrap();
        let levels = player.output.as_ref().unwrap().volume();
        assert_eq!(levels.volume(), 0.5);
        assert!(levels.muted());
        assert!(!player.dsp_params.is_edit_preview_active());
        assert_eq!(player.speed(), 1.25);
        drop(player);
        let mut restored = Player::new();
        restored.configure_output(Some(selected.id.clone()), 0.45);
        restored.play(&path, false, None).unwrap();
        assert_eq!(restored.selected_output(), Some(selected.id.as_str()));
        assert_eq!(restored.output.as_ref().unwrap().volume().volume(), 0.45);
        drop(restored);
        let mut missing = Player::new();
        missing.configure_output(Some("invalid-id".into()), 0.3);
        missing.play(&path, false, None).unwrap();
        assert!(missing.output_available());
        assert_eq!(missing.selected_output(), None);
        assert!(missing.output_name().unwrap().starts_with("Замена"));
        assert_eq!(missing.output.as_ref().unwrap().volume().volume(), 0.3);
    }

    #[test]
    fn opening_volume_changes_only_at_session_boundaries() {
        let mut player = Player::new();
        player.clock = Some(Arc::new(AudioClock::new()));
        player.set_muted(true);
        for level in [0.0, 0.5, 1.0] {
            player.begin_session(Some(level));
            assert_eq!(player.volume(), level);
            assert!(player.muted());
            player.set_volume(0.23);
            player.pause();
            player.seek(25_000).unwrap();
            player.resume();
            player.set_loop(Some(10_000), Some(80_000));
            player.set_speed(1.25);
            player.restart().unwrap();
            assert_eq!(player.volume(), 0.23);
            player.begin_session(None);
            assert_eq!(player.volume(), 0.23);
            assert!(player.muted());
        }
    }

    #[test]
    fn stop_clears_only_the_file_preview() {
        let mut player = Player::new();
        player.set_speed(1.5);
        player.set_edit_preview(true, 0., 1., 0., 0.8, -24.);
        assert!(player.dsp_params.is_edit_preview_active());
        player.stop();
        assert!(!player.dsp_params.is_edit_preview_active());
        assert_eq!(player.speed(), 1.5);
    }

    #[test]
    fn player_restart_resets_clock_and_unpauses() {
        let mut player = Player::new();
        player.clock = Some(Arc::new(AudioClock::new()));
        player.pause();
        player.seek(2_000_000).unwrap();
        player.restart().unwrap();
        assert_eq!(player.position_us(), Some(0));
        assert!(!player.clock().unwrap().is_paused());
        assert!(player.worker.is_none());
    }

    #[test]
    fn interrupted_publication_preserves_stereo_and_speed() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(1);
        let mut offset = 0;
        let stereo = [1.0, -1.0, 0.5, -0.5];
        for pair in [[1.0, -1.0], [0.5, -0.5]] {
            publish(&mut tx, &stereo, &mut offset, 2.0);
            let frame = rx.pop().unwrap();
            assert_eq!(frame.samples, pair);
            assert_eq!(frame.speed, 2.0);
        }
        assert_eq!(offset, stereo.len());
    }

    #[test]
    fn old_end_cannot_skip_a_track_after_seek() {
        let mut player = Player::new();
        let clock = Arc::new(AudioClock::new());
        player.clock = Some(clock.clone());
        let old = clock.generation();
        player.seek(7_000_000).unwrap();
        clock.mark_audio_ended(old);
        assert!(!clock.audio_ended());
        let (ctrl, _rx) = crossbeam_channel::unbounded();
        let (tx, events) = crossbeam_channel::unbounded();
        player.worker = Some(DecodeWorker {
            ctrl,
            events,
            thread: None,
        });
        tx.send((old, AudioEvent::Ended)).unwrap();
        assert_eq!(player.events().count(), 0);
        player.track_generation = old;
        tx.send((old, AudioEvent::OpenFailed("bad file".into())))
            .unwrap();
        assert!(matches!(
            player.events().next(),
            Some(AudioEvent::OpenFailed(_))
        ));
        player.stop();
        tx.send((old, AudioEvent::OpenFailed("late".into())))
            .unwrap();
        assert_eq!(player.events().count(), 0);
    }

    #[test]
    fn prepared_music_resumes_from_a_full_paused_ring() {
        let mut player = Player::new();
        let (producer, mut consumer) = rtrb::RingBuffer::new(4);
        let clock = Arc::new(AudioClock::new());
        clock.set_paused(true);
        let generation = clock.invalidate(0);
        player.clock = Some(clock.clone());
        player.worker = Some(
            DecodeWorker::spawn(producer, clock.clone(), DspSharedParams::new(), 48_000).unwrap(),
        );
        let dec = MockDecoder {
            pos_us: 0,
            sample_rate: 48_000,
            seeks: Arc::new(Mutex::new(Vec::new())),
        };
        player
            .send(generation, AudioCommand::LoadPreparedMusic(Box::new(dec)))
            .unwrap();
        player
            .worker
            .as_ref()
            .unwrap()
            .events
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        clock.acknowledge_drain(generation);
        for paused in [true, false] {
            if !paused {
                player.resume();
            }
            for _ in 0..200 {
                if consumer.slots() == 4 {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(consumer.slots(), 4);
            assert_eq!(clock.is_paused(), paused);
            for _ in 0..4 {
                assert!(consumer.pop().is_ok());
            }
        }
    }

    #[test]
    fn test_loop_b_to_a_seeks_on_audio_stream() {
        let mut player = Player::new();
        let (producer, _consumer) = rtrb::RingBuffer::new(4);
        let clock = Arc::new(AudioClock::new());
        player.clock = Some(clock.clone());
        player.worker = Some(
            DecodeWorker::spawn(producer, clock.clone(), DspSharedParams::new(), 48_000).unwrap(),
        );
        let seeks = Arc::new(Mutex::new(Vec::new()));
        let dec = MockDecoder {
            pos_us: 0,
            sample_rate: 48_000,
            seeks: seeks.clone(),
        };
        let generation = clock.invalidate(0);
        player
            .send(generation, AudioCommand::LoadExternal(Box::new(dec)))
            .unwrap();
        player.set_loop(Some(100_000), Some(250_000));
        player
            .worker
            .as_ref()
            .unwrap()
            .events
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        clock.set_position_us(260_000);
        clock.acknowledge_drain(generation);
        for _ in 0..200 {
            if !seeks.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let recorded = seeks.lock().unwrap().clone();
        assert_eq!(recorded, vec![100_000]);
        // Shutdown must work without the next drain acknowledgement.
    }
}
