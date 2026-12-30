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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    InstallSuccessor(PreparedSuccessor),
    AdoptSuccessor {
        token: u64,
        base_us: u64,
    },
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
            Self::InstallSuccessor(_) => "InstallSuccessor(<decoder>)",
            Self::AdoptSuccessor { .. } => "AdoptSuccessor",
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

pub struct PreparedSuccessor {
    token: u64,
    decoder: Box<dyn AudioDecoder>,
    head: Vec<f32>,
    dsp_version: u64,
    started: bool,
}

struct GaplessReady {
    decoder: PreparedSuccessor,
    started: AudioEvent,
}

struct GaplessPending {
    token: u64,
    path: PathBuf,
    cancel: Arc<AtomicBool>,
    ready: Option<Receiver<anyhow::Result<GaplessReady>>>,
    started: Option<AudioEvent>,
}

impl Drop for GaplessPending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(crate) struct GaplessCommit {
    pub token: u64,
    pub path: PathBuf,
    pub started: AudioEvent,
}

fn gapless_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav") || ext.eq_ignore_ascii_case("flac"))
}

fn gapless_neutral(dsp: &DspSharedParams) -> bool {
    dsp.speed() == 1.0
        && !dsp.is_edit_preview_active()
        && !dsp.selection_only()
        && (!dsp.is_eq_enabled() || (dsp.preamp() == 0.0 && (0..10).all(|i| dsp.band(i) == 0.0)))
}

fn prepare_successor(
    path: &Path,
    rate: u32,
    token: u64,
    dsp_version: u64,
    cancel: &AtomicBool,
) -> anyhow::Result<GaplessReady> {
    anyhow::ensure!(!cancel.load(Ordering::Acquire), "cancelled successor");
    // Explicit native decoder; never fall back to FFmpeg on the speculative path.
    let mut decoder = Box::new(audio_dec::SymphoniaDecoder::open_gapless(path, rate)?);
    let format = decoder
        .gapless_format()
        .ok_or_else(|| anyhow::anyhow!("incompatible successor"))?;
    let mut head = Vec::new();
    let mut packet = Vec::new();
    let mut eof = false;
    for _ in 0..64 {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "cancelled successor");
        eof = decoder.decode_next_packet(&mut packet)? == audio_dec::DecodeStatus::Eof;
        anyhow::ensure!(
            packet.len().is_multiple_of(2)
                && head.len().saturating_add(packet.len()) <= rate as usize,
            "oversized successor head"
        );
        head.extend_from_slice(&packet);
        if eof || head.len() >= rate as usize / 2 {
            break;
        }
    }
    // Interleaved stereo length equals sample rate for exactly 0.5 seconds.
    anyhow::ensure!(
        !head.is_empty()
            && head.len().is_multiple_of(2)
            && head.len() <= rate as usize
            && (eof || head.len() >= rate as usize / 2)
            && decoder.gapless_format() == Some(format),
        "incompatible or oversized successor head"
    );
    let started = AudioEvent::Started {
        sample_rate: decoder.sample_rate(),
        channels: decoder.channels(),
        duration_us: decoder.duration_us(),
        cover: decoder.take_gapless_cover(),
        info: decoder.track_info(),
    };
    anyhow::ensure!(
        !cancel.load(Ordering::Acquire) && decoder.gapless_format() == Some(format),
        "successor changed during preparation"
    );
    Ok(GaplessReady {
        decoder: PreparedSuccessor {
            token,
            decoder,
            head,
            dsp_version,
            started: false,
        },
        started,
    })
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

impl Recovery {
    fn begin_default(&mut self) -> bool {
        if matches!(self, Self::Ready) {
            *self = Self::TriedDefault;
            true
        } else {
            *self = Self::Offline;
            false
        }
    }

    fn adopted(&mut self) {
        *self = Self::Ready;
    }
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
    gapless: Option<GaplessPending>,
    gapless_slot: Arc<()>,
    gapless_base: Option<(u64, u64)>,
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
            gapless: None,
            gapless_slot: Arc::new(()),
            gapless_base: None,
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
        self.gapless_base = None;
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
        self.clock.as_ref().map(|c| {
            let base = self
                .gapless_base
                .filter(|(generation, _)| *generation == c.generation())
                .map_or(0, |(_, base)| base);
            c.position_us().saturating_sub(base)
        })
    }

    pub fn at_initial_generation(&self) -> bool {
        self.gapless_base.is_none()
            && self
                .clock()
                .is_some_and(|c| c.generation() == self.track_generation)
    }

    /// Begin a single bounded off-thread preload. The UI owns the exact queue
    /// occurrence/revision mapped to the unique nonzero transition token.
    pub(crate) fn prepare_gapless(&mut self, path: &Path, token: u64) -> bool {
        if self.gapless.is_some()
            || Arc::strong_count(&self.gapless_slot) != 1
            || self.switch.is_some()
            || !self.output_available()
            || self.has_video()
            || self.music_version.is_none()
            || self.music.as_ref().is_none_or(|p| !gapless_path(p))
            || !gapless_path(path)
            || self.loop_points.get() != (None, None)
            || !gapless_neutral(&self.dsp_params)
            || token == 0
            || token > u64::MAX >> 1
            || self.clock.as_ref().is_none_or(|clock| clock.audio_ended())
        {
            return false;
        }
        let Some(clock) = self.clock.as_ref() else {
            return false;
        };
        // Arm before the speculative work starts; a real starvation during
        // preparation must disqualify this transition too, not only after
        // installation into the decoder worker.
        if !clock.arm_transition(token) {
            return false;
        }
        let rate = self.sample_rate();
        let dsp_version = self.dsp_params.version();
        let (tx, ready) = crossbeam_channel::bounded(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancellation = cancel.clone();
        let slot = self.gapless_slot.clone();
        let source = path.to_path_buf();
        if thread::Builder::new()
            .name("audio-successor".into())
            .spawn(move || {
                let result = prepare_successor(&source, rate, token, dsp_version, &cancellation);
                let _ = tx.send(result);
                drop(slot);
            })
            .is_err()
        {
            clock.cancel_transition(token);
            return false;
        }
        self.gapless = Some(GaplessPending {
            token,
            path: path.to_path_buf(),
            cancel,
            ready: Some(ready),
            started: None,
        });
        true
    }

    /// Controller can distinguish a rejected/cancelled preparation from one
    /// still pending, without re-attempting the same queue occurrence.
    pub(crate) fn gapless_pending_token(&self) -> Option<u64> {
        self.gapless.as_ref().map(|pending| pending.token)
    }

    /// Poll on the UI timer before ordinary events, switching, or mutations.
    pub(crate) fn poll_gapless(&mut self) -> Option<GaplessCommit> {
        if let Some(commit) = self.take_gapless_commit() {
            return Some(commit);
        }
        let token = self.gapless.as_ref()?.token;
        let clock = self.clock.as_ref()?.clone();
        if clock.audio_ended()
            || !gapless_neutral(&self.dsp_params)
            || self.switch.is_some()
            || !self.output_available()
            || self.loop_points.get() != (None, None)
            || !clock.is_transition_pending(token)
        {
            return self.cancel_gapless();
        }
        let state = self.gapless.as_mut()?;
        if let Some(ready) = &state.ready {
            let result = match ready.try_recv() {
                Ok(result) => result,
                Err(crossbeam_channel::TryRecvError::Empty) => return None,
                Err(_) => Err(anyhow::anyhow!("successor worker disconnected")),
            };
            state.ready = None;
            if let Ok(ready) = result
                && ready.decoder.dsp_version == self.dsp_params.version()
                && clock.is_transition_pending(state.token)
            {
                state.started = Some(ready.started);
                if self
                    .send(
                        clock.generation(),
                        AudioCommand::InstallSuccessor(ready.decoder),
                    )
                    .is_ok()
                {
                    return None;
                }
            }
            return self.cancel_gapless();
        }
        None
    }

    /// Commit already won the race, or revoke it before changing a session.
    pub(crate) fn cancel_gapless(&mut self) -> Option<GaplessCommit> {
        let token = self.gapless.as_ref()?.token;
        if let Some(clock) = &self.clock {
            clock.cancel_transition(token);
        }
        if let Some(commit) = self.take_gapless_commit() {
            return Some(commit);
        }
        self.gapless = None;
        if let Some(worker) = &self.worker {
            worker.wake();
        }
        None
    }

    fn take_gapless_commit(&mut self) -> Option<GaplessCommit> {
        let clock = self.clock.as_ref()?;
        let (token, base_us) = clock.committed_transition()?;
        if self.gapless.as_ref()?.token != token {
            return None;
        }
        let mut state = self.gapless.take()?;
        let started = state.started.take()?;
        if let AudioEvent::Started { info, .. } = &started {
            self.music_version = info.source_version;
        }
        self.music = Some(state.path.clone());
        self.gapless_base = Some((clock.generation(), base_us));
        // A subsequent seek can clear the clock token before the worker gets
        // scheduled. Send adoption explicitly before any subsequent command.
        let _ = self.send(
            clock.generation(),
            AudioCommand::AdoptSuccessor { token, base_us },
        );
        Some(GaplessCommit {
            token,
            path: state.path.clone(),
            started,
        })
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
            if !self.recovery.begin_default() {
                self.pause();
                return Some(Err(anyhow::anyhow!(
                    "аудиовыход недоступен, выберите устройство"
                )));
            }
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
        self.gapless_base = None;
        self.recovery.adopted();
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
        // Controller reconciles any returned commit before invoking seek.
        let _ = self.cancel_gapless();
        self.gapless_base = None;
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
        let _ = self.cancel_gapless();
        self.gapless_base = None;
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
    transition: u64,
) {
    for &samples in pending[*offset..].as_chunks::<2>().0 {
        if producer
            .push(OutputFrame {
                samples,
                speed,
                transition,
            })
            .is_err()
        {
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
    let mut successor: Option<PreparedSuccessor> = None;
    let mut pending_token = 0;
    let mut track_base_us = 0;

    loop {
        while let Ok((id, cmd)) = ctrl.try_recv() {
            match cmd {
                AudioCommand::Shutdown => return,
                AudioCommand::InstallSuccessor(next) => {
                    // A late preparation never turns terminal padding into
                    // an apparent gapless transition. No new producer exists.
                    let compatible = id == generation
                        && id == clock.generation()
                        && !video
                        && !eof
                        && loop_points.is_none()
                        && successor.is_none()
                        && gapless_neutral(&dsp_params)
                        && dsp_params.version() == next.dsp_version
                        && clock.is_transition_pending(next.token)
                        && next.decoder.gapless_format().is_some_and(|format| {
                            current.as_ref().and_then(|dec| dec.gapless_format()) == Some(format)
                        });
                    if compatible {
                        successor = Some(next);
                        clock.clear_output_terminal(generation);
                    } else {
                        clock.cancel_transition(next.token);
                    }
                    continue;
                }
                AudioCommand::AdoptSuccessor { token, base_us } => {
                    if successor
                        .as_ref()
                        .is_some_and(|next| next.token == token && next.started)
                    {
                        current = successor.take().map(|next| next.decoder);
                        track_base_us = base_us;
                        eof = false;
                    }
                    continue;
                }
                AudioCommand::SetLoop { a_us, b_us } => {
                    loop_points = a_us.zip(b_us).filter(|(a, b)| a < b);
                    continue;
                }
                AudioCommand::Seek(_) if id != clock.generation() => continue,
                _ => {}
            }
            generation = id;
            if let Some(next) = successor.take() {
                clock.cancel_transition(next.token);
            }
            pending_token = 0;
            track_base_us = 0;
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

        // A seek/stop invalidates the generation only after the controller
        // has queued adoption (if commit won). Process that command before
        // interpreting a now-cleared clock token as cancellation.
        if generation != clock.generation() {
            thread::park_timeout(Duration::from_millis(2));
            continue;
        }
        if let Some(next) = &successor {
            let token = next.token;
            if let Some((committed, base_us)) = clock.committed_transition()
                && committed == token
                && next.started
            {
                current = successor.take().map(|next| next.decoder);
                track_base_us = base_us;
                eof = false;
            } else if !clock.is_transition_pending(token)
                || !gapless_neutral(&dsp_params)
                || dsp_params.version() != next.dsp_version
                || loop_points.is_some()
            {
                // A failed CAS means the callback may have just committed.
                // Do not discard its decoder until the outcome is known.
                clock.cancel_transition(token);
                if let Some((committed, base_us)) = clock.committed_transition()
                    && committed == token
                    && next.started
                {
                    current = successor.take().map(|next| next.decoder);
                    track_base_us = base_us;
                    eof = false;
                } else if generation == clock.generation() {
                    successor = None;
                    if pending_token == token {
                        pending.clear();
                        pending_off = 0;
                        pending_token = 0;
                    }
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
            && (clock.position_us().saturating_sub(track_base_us) >= b
                || (eof && empty && pending_off == pending.len()))
        {
            if clock.begin_loop(generation) {
                generation += 1;
                track_base_us = 0;
                pending_token = 0;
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
            publish(
                &mut producer,
                &pending,
                &mut pending_off,
                dsp.speed(),
                pending_token,
            );
        }
        // Old PCM was published in order. Only at true decoder EOF may a
        // validated prepared head enter the existing ring, carrying its token.
        if eof
            && pending_off == pending.len()
            && let Some(next) = successor.as_mut()
        {
            if !next.started {
                if next
                    .decoder
                    .gapless_format()
                    .is_none_or(|format| dec.gapless_format() != Some(format))
                {
                    clock.cancel_transition(next.token);
                    successor = None;
                } else {
                    pending.clear();
                    pending_off = 0;
                    pending_token = next.token;
                    dsp.reset_playback_pos(0);
                    dsp.process_packet(&next.head, &mut pending, &dsp_params);
                    next.head.clear();
                    next.started = true;
                    publish(
                        &mut producer,
                        &pending,
                        &mut pending_off,
                        1.0,
                        pending_token,
                    );
                }
            }
            // Preserve the old decoder while the callback owns commit/cancel.
            thread::park_timeout(Duration::from_millis(2));
            continue;
        }
        let full = pending_off < pending.len() || producer.slots() == 0;
        if full || eof {
            if eof && pending_off == pending.len() && successor.is_none() {
                clock.mark_output_terminal(generation);
            }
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
        pending_token = 0;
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

    #[test]
    fn recovery_success_rearms_independent_endpoint_loss() {
        let mut recovery = Recovery::Ready;
        for _ in 0..2 {
            assert!(recovery.begin_default());
            recovery.adopted();
        }
        assert!(recovery.begin_default());
        assert!(!recovery.begin_default());
        assert!(!recovery.begin_default());
    }

    #[test]
    fn gapless_requires_neutral_dsp_and_local_lossless_extensions() {
        let shared = DspSharedParams::new();
        assert!(gapless_neutral(&shared));
        shared.set_band(1, 2.0);
        assert!(!gapless_neutral(&shared));
        shared.set_eq_enabled(false);
        assert!(gapless_neutral(&shared));
        shared.set_speed(1.05);
        assert!(!gapless_neutral(&shared));
        assert!(gapless_path(Path::new("tone.WAV")));
        assert!(gapless_path(Path::new("tone.flac")));
        assert!(!gapless_path(Path::new("tone.mp3")));
    }

    fn write_wav(path: &Path, frames: &[[i16; 2]], rate: u32) {
        use std::io::Write;
        let mut file = std::fs::File::create(path).unwrap();
        let size = (frames.len() * 4) as u32;
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + size).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        file.write_all(&16u32.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&2u16.to_le_bytes()).unwrap();
        file.write_all(&rate.to_le_bytes()).unwrap();
        file.write_all(&(rate * 4).to_le_bytes()).unwrap();
        file.write_all(&4u16.to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&size.to_le_bytes()).unwrap();
        for pair in frames {
            for sample in pair {
                file.write_all(&sample.to_le_bytes()).unwrap();
            }
        }
    }

    #[test]
    fn speculative_preparation_rejects_mismatch_cancel_and_replaced_source() {
        let dir = crate::files::test_dir();
        let path = dir.join("next.wav");
        write_wav(&path, &[[1000, -1000]; 16], 48_000);
        let cancel = AtomicBool::new(false);
        let version = DspSharedParams::new().version();
        assert!(prepare_successor(&path, 44_100, 1, version, &cancel).is_err());
        cancel.store(true, Ordering::Release);
        assert!(prepare_successor(&path, 48_000, 1, version, &cancel).is_err());
        cancel.store(false, Ordering::Release);
        let ready = prepare_successor(&path, 48_000, 1, version, &cancel).unwrap();
        assert!(matches!(
            ready.started,
            AudioEvent::Started { cover: None, .. }
        ));
        assert_eq!(ready.decoder.decoder.gapless_format(), Some((48_000, 2)));
        write_wav(&path, &[[2000, -2000]; 17], 48_000);
        assert_eq!(ready.decoder.decoder.gapless_format(), None);
        drop(ready.decoder);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cancelled_preparation_clears_player_reservation() {
        let mut player = Player::new();
        let clock = Arc::new(AudioClock::new());
        player.clock = Some(clock.clone());
        let (tx, ready) = crossbeam_channel::bounded(1);
        assert!(clock.arm_transition(3));
        let cancellation = Arc::new(AtomicBool::new(false));
        player.gapless = Some(GaplessPending {
            token: 3,
            path: "test.wav".into(),
            cancel: cancellation.clone(),
            ready: Some(ready),
            started: None,
        });
        assert_eq!(player.gapless_pending_token(), Some(3));
        assert!(clock.cancel_transition(3));
        assert!(player.poll_gapless().is_none());
        assert_eq!(player.gapless_pending_token(), None);
        assert!(cancellation.load(Ordering::Acquire));
        assert!(tx.send(Err(anyhow::anyhow!("obsolete"))).is_err());
    }

    fn collect_real_worker(
        path: &Path,
        next: Option<&Path>,
        frames: usize,
        callback_frames: usize,
        mut observe: impl FnMut(&[f32]),
    ) -> (Option<(u64, u64)>, u64) {
        use crate::audio::output::{TestCallback, VolumeState};
        assert!(frames.is_multiple_of(callback_frames));
        let clock = Arc::new(AudioClock::new());
        let generation = clock.invalidate(0);
        let dsp = DspSharedParams::new();
        let (producer, consumer) = rtrb::RingBuffer::new(callback_frames * 2);
        let worker = DecodeWorker::spawn(producer, clock.clone(), dsp.clone(), 48_000).unwrap();
        worker
            .send(generation, AudioCommand::Load(path.to_path_buf()))
            .unwrap();
        assert!(matches!(
            worker
                .events
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .1,
            AudioEvent::Started { .. }
        ));
        clock.acknowledge_drain(generation);
        if let Some(next) = next {
            assert!(clock.arm_transition(1));
            let ready =
                prepare_successor(next, 48_000, 1, dsp.version(), &AtomicBool::new(false)).unwrap();
            worker
                .send(generation, AudioCommand::InstallSuccessor(ready.decoder))
                .unwrap();
        }
        let volume = VolumeState::default();
        volume.set_volume(1.0);
        let mut callback = TestCallback::new(consumer, 48_000);
        let mut out = vec![0.0; callback_frames * 2];
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        for _ in 0..frames / callback_frames {
            while callback.available_frames() < callback_frames
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                callback.available_frames() >= callback_frames,
                "worker did not produce enough PCM"
            );
            assert!(!callback.fill(&mut out, &clock, &volume));
            observe(&out);
        }
        let transition = clock.committed_transition();
        assert_eq!(clock.generation(), generation);
        (transition, clock.position_us())
    }

    #[test]
    fn real_gapless_worker_pcm_matches_unsplit_and_commits_at_first_successor_frame() {
        let dir = crate::files::test_dir();
        let a = dir.join("a.wav");
        let b = dir.join("b.wav");
        let whole = dir.join("whole.wav");
        // The 61-frame split falls in the middle of an eight-frame callback.
        let frames: Vec<_> = (0..80).map(|i| [1000 + i * 7, -2000 + i * 9]).collect();
        write_wav(&a, &frames[..61], 48_000);
        write_wav(&b, &frames[61..], 48_000);
        write_wav(&whole, &frames, 48_000);
        let mut joined = Vec::new();
        let mut reference = Vec::new();
        let (token, position) =
            collect_real_worker(&a, Some(&b), 80, 8, |out| joined.extend_from_slice(out));
        let (no_token, reference_position) =
            collect_real_worker(&whole, None, 80, 8, |out| reference.extend_from_slice(out));
        assert_eq!(joined, reference);
        assert!(joined.iter().all(|sample| *sample != 0.0));
        assert_eq!(
            token,
            Some((1, (61.0_f64 * 1_000_000.0 / 48_000.0).round() as u64))
        );
        assert_eq!(no_token, None);
        assert_eq!(position, reference_position);
        for path in [a, b, whole] {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    #[ignore = "requires existing Wave03 generated synthetic KOMA_TEST_AUDIO_DIR/01.flac"]
    fn real_gapless_flac_duplicate_occurrence_matches_native_reference() {
        let dir = std::env::var_os("KOMA_TEST_AUDIO_DIR")
            .expect("set synthetic Wave03 audio fixture directory");
        let path = PathBuf::from(dir).join("01.flac");
        // scripts/wave03_fixtures.py: 16 seconds, 48 kHz, stereo native FLAC.
        let frames = 16 * 48_000;
        let mut reference = Vec::with_capacity(frames * 2);
        let (none, duration) = collect_real_worker(&path, None, frames, 1024, |out| {
            reference.extend_from_slice(out)
        });
        assert_eq!(none, None);
        assert_eq!(duration, 16_000_000);
        assert_eq!(reference.len(), frames * 2);
        assert!(reference.iter().any(|sample| sample.abs() > 0.1));
        let mut compared = 0;
        let (commit, duration) = collect_real_worker(&path, Some(&path), frames * 2, 1024, |out| {
            let offset = compared % reference.len();
            assert_eq!(out, &reference[offset..offset + out.len()]);
            compared += out.len();
        });
        assert_eq!(compared, reference.len() * 2);
        assert_eq!(commit, Some((1, 16_000_000)));
        assert_eq!(duration, 32_000_000);
    }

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
            publish(&mut tx, &stereo, &mut offset, 2.0, 0);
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
