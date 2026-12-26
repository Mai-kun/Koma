//! Контроллер плеера: аудио-поток декодирования (Box<dyn AudioDecoder> ->
//! ring buffer), команды и события.
//!
//! Поток декодирования живёт в выделенном потоке (инвариант AGENT.md №3):
//! читает пакеты из декодера и пишет стерео PCM в producer-конец SPSC-кольца
//! с мягким сном, когда буфер полон. seek/замена трека запрашивают осушение
//! кольца по номеру поколения: RT-колбэк вычитает и выбрасывает содержимое
//! при ближайшем вызове, а поток декодирования дожидается подтверждения
//! перед записью нового PCM — без щелчков.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::audio::clock::AudioClock;
use crate::audio::dsp::{DspProcessor, DspSharedParams, EqPreset};
use crate::audio::output::{AudioOutput, OutputFrame};
use crate::media::audio_dec::{self, AudioDecoder};
use crate::media::video_dec::VideoSession;

/// Команды UI-потока -> потоку декодирования.
pub enum AudioCommand {
    /// Загрузить трек (открыть декодер и начать воспроизведение с 0).
    Load(PathBuf),
    /// Подключить готовый декодер (аудиопоток из видео-контейнера: пакеты
    /// приходят из единого demux-потока, см. `video_dec::ChannelAudioDecoder`).
    LoadExternal(Box<dyn AudioDecoder>),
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
    ctrl_tx: Sender<(u64, AudioCommand)>,
    ctrl_rx: Receiver<(u64, AudioCommand)>,
    events_tx: Sender<(u64, AudioEvent)>,
    events_rx: Receiver<(u64, AudioEvent)>,
    output: Option<AudioOutput>,
    clock: Option<Arc<AudioClock>>,
    /// Metadata belongs to the track, even after an immediate seek.
    track_generation: u64,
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
            track_generation: 0,
            underruns: None,
            dsp_params: DspSharedParams::new(),
            worker: None,
            video: None,
        }
    }

    /// Канал событий (UI-поток опрашивает).
    pub fn events(&self) -> impl Iterator<Item = AudioEvent> + '_ {
        self.events_rx.try_iter().filter_map(|(generation, event)| {
            let current = match event {
                AudioEvent::Started { .. } => generation == self.track_generation,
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
        self.ctrl_tx
            .send((generation, command))
            .map_err(|_| anyhow::anyhow!("поток декодирования не отвечает"))?;
        worker.thread().unpark();
        Ok(())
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
        clock.set_speed(self.dsp_params.speed());
        let underruns = output.underruns();
        let worker = {
            let ctrl_rx = self.ctrl_rx.clone();
            let events_tx = self.events_tx.clone();
            let clock = Arc::clone(&clock);
            let dsp_params = Arc::clone(&self.dsp_params);
            let output_rate = output.sample_rate;
            thread::Builder::new()
                .name("audio-decode".into())
                .spawn(move || {
                    decode_worker(ctrl_rx, events_tx, producer, clock, dsp_params, output_rate)
                })?
        };
        self.output = Some(output);
        self.clock = Some(clock);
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
        if self.video.is_some() {
            self.stop();
        }
        self.ensure_output()?;
        if let Some(out) = &self.output {
            out.arm_underruns();
        }
        self.reset_track(false);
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
        early: Option<JoinHandle<anyhow::Result<VideoSession>>>,
    ) -> anyhow::Result<crate::media::video_dec::VideoInfo> {
        self.stop();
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
        self.send(self.track_generation, AudioCommand::SetLoop { a_us, b_us })
            .ok();
    }

    /// Возобновить воспроизведение.
    pub fn resume(&mut self) {
        if let Some(clock) = &self.clock {
            clock.set_paused(false);
        }
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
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
        // Gain and fades preview a single file. They must not leak into
        // another decoder when navigation bypasses the editor's Close button.
        if self.dsp_params.is_edit_preview_active() {
            self.set_edit_preview(false, 0., 0., 0., 0., 0.);
        }
        if self.clock.is_some() {
            self.reset_track(true);
            let _ = self.send(self.track_generation, AudioCommand::Stop);
            self.video = None;
        }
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
        let _ = self.send(self.track_generation, AudioCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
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
            let decoder = match cmd {
                AudioCommand::Load(path) => audio_dec::open_decoder(&path, output_rate),
                AudioCommand::LoadExternal(dec) => Ok(dec),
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
                        .send((generation, AudioEvent::Error(err.to_string())))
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
        if pending_off < pending.len() || producer.slots() == 0 {
            thread::park_timeout(Duration::from_millis(if clock.is_paused() {
                20
            } else {
                2
            }));
            continue;
        }
        if eof {
            if producer.slots() == capacity && !clock.is_paused() {
                clock.mark_audio_ended(generation);
                events.send((generation, AudioEvent::Ended)).ok();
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
        assert!(player.ctrl_rx.is_empty());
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
        player.events_tx.send((old, AudioEvent::Ended)).unwrap();
        assert_eq!(player.events().count(), 0);
    }

    #[test]
    fn test_loop_b_to_a_seeks_on_audio_stream() {
        let mut player = Player::new();
        let (producer, _consumer) = rtrb::RingBuffer::new(4);
        let clock = Arc::new(AudioClock::new());
        player.clock = Some(clock.clone());
        let worker_clock = clock.clone();
        let ctrl = player.ctrl_rx.clone();
        let events = player.events_tx.clone();
        player.worker = Some(thread::spawn(move || {
            decode_worker(
                ctrl,
                events,
                producer,
                worker_clock,
                DspSharedParams::new(),
                48_000,
            );
        }));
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
            .events_rx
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
