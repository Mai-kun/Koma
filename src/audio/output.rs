//! Аудиовыход cpal + SPSC ring buffer (rtrb).
//!
//! Инвариант (AGENT.md №3): RT-колбэк cpal строго lock-free и zero-alloc —
//! только чтение из SPSC ring buffer и атомики. Никаких Mutex/RwLock,
//! аллокаций и системных вызовов в колбэке.
//!
//! Конвертация стерео -> N-каналов устройства и сглаживание гейна выполняются
//! прямо в колбэке (нулевые аллокации); производитель (поток декодирования)
//! всегда пишет interleaved stereo f32 на частоте устройства.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};

use super::clock::AudioClock;

#[derive(Debug)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
}

fn stream_failed(kind: cpal::ErrorKind) -> bool {
    // CPAL reports automatic reroutes, scheduling warnings and transient
    // underruns through this same callback. Those streams are still running.
    !matches!(
        kind,
        cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::Xrun
    )
}

/// Ёмкость кольца: ~0.5 сек стерео PCM.
const BUFFER_SECONDS: f64 = 0.5;
/// Предпочтительная частота устройства.
const PREFERRED_RATE: u32 = 48_000;
/// Шаг сглаживания гейна за кадр (плавный fade при pause/mute/громкости —
/// без щелчков). За ~120 кадров (~2.5 мс на 48 кГц) гейн доходит до цели.
const GAIN_STEP: f32 = 0.03;

/// Громкость как AtomicU32 (f32::to_bits) — атомарный обмен f32 без CAS-цикла.
#[derive(Debug, Default)]
pub struct VolumeState {
    bits: AtomicU32,
    muted: AtomicBool,
}

impl VolumeState {
    pub fn set_volume(&self, volume: f32) {
        self.bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.bits.load(Ordering::Relaxed))
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }
}

/// A stereo pair and the speed at which DSP produced it are indivisible.
/// Speed changes can reach the head of the queue partway through a callback.
#[derive(Clone, Copy, Debug)]
pub struct OutputFrame {
    pub samples: [f32; 2],
    pub speed: f32,
    /// Zero for ordinary PCM; unique nonzero token tags successor PCM.
    pub transition: u64,
}

struct Callback {
    audio: rtrb::Consumer<OutputFrame>,
    viz: rtrb::Producer<f32>,
    gain: f32,
    saw_data: bool,
    remainder_us: f64,
    channels: usize,
    sample_rate: u32,
}

fn advance(
    clock: &AudioClock,
    generation: u64,
    media_frames: f64,
    sample_rate: u32,
    remainder: &mut f64,
) -> bool {
    if media_frames == 0.0 {
        return clock.generation() == generation;
    }
    let elapsed = *remainder + media_frames * 1_000_000.0 / f64::from(sample_rate);
    let whole = elapsed.round();
    *remainder = elapsed - whole;
    clock.advance_output(generation, whole as u64)
}

impl Callback {
    /// Returns true for actual partial/empty starvation, excluding known terminal padding.
    fn fill(
        &mut self,
        data: &mut [f32],
        clock: &AudioClock,
        volume: &VolumeState,
        visualize: bool,
    ) -> bool {
        data.fill(0.0);
        let generation = clock.generation();
        if !clock.drained(generation) {
            // The producer can still be writing old frames until it requests
            // this drain. Never acknowledge a different (e.g. newer) seek.
            if clock.can_drain(generation) {
                let avail = self.audio.slots();
                if let Ok(chunk) = self.audio.read_chunk(avail) {
                    chunk.commit_all();
                    self.gain = 0.0;
                    self.saw_data = false;
                    self.remainder_us = 0.0;
                    clock.acknowledge_drain(generation);
                }
            }
            return false;
        }
        if clock.is_paused() || clock.audio_ended() {
            return false;
        }
        let requested = data.len() / self.channels;
        let target = if volume.muted() { 0.0 } else { volume.volume() };
        // Bounded by the available snapshot: canceled tags cannot consume
        // destination slots, and producer activity cannot prolong this callback.
        let mut available = self.audio.slots();
        let mut written = 0;
        let mut valid = true;
        while available > 0 && written < requested && valid {
            let count = available.min(requested - written);
            let Ok(chunk) = self.audio.read_chunk(count) else {
                break;
            };
            let (first, second) = chunk.as_slices();
            let mut media_frames = 0.0;
            for src in first.iter().chain(second) {
                if src.transition != 0 && !clock.accepted_transition(src.transition) {
                    if !clock.is_transition_pending(src.transition) {
                        continue; // canceled or stale, not part of the output clock
                    }
                    // Commit at the precise old/new sample boundary, carrying
                    // the fractional microseconds instead of resetting them.
                    valid = advance(
                        clock,
                        generation,
                        media_frames,
                        self.sample_rate,
                        &mut self.remainder_us,
                    );
                    media_frames = 0.0;
                    if !valid {
                        break;
                    }
                    if !clock.commit_transition(generation, src.transition) {
                        continue;
                    }
                }
                self.gain += (target - self.gain) * GAIN_STEP;
                let [l, r] = src.samples.map(|sample| sample * self.gain);
                let mono = (l + r) * 0.5;
                if visualize {
                    let _ = self.viz.push(mono);
                }
                let dst = &mut data[written * self.channels..(written + 1) * self.channels];
                if self.channels == 1 {
                    dst[0] = mono;
                } else {
                    dst[0] = l;
                    dst[1] = r;
                }
                written += 1;
                media_frames += f64::from(src.speed);
            }
            // Publish time before freeing slots, as the worker may mark EOF.
            valid = valid
                && advance(
                    clock,
                    generation,
                    media_frames,
                    self.sample_rate,
                    &mut self.remainder_us,
                );
            chunk.commit_all();
            available -= count;
        }
        if !valid || clock.generation() != generation {
            data.fill(0.0);
            return false;
        }
        self.saw_data |= written > 0;
        let starved = self.saw_data
            && written < requested
            && !clock.output_terminal(generation)
            && !clock.audio_ended();
        if starved {
            clock.mark_output_starved(generation);
        }
        starved
    }
}

/// Выходной аудиопоток cpal. Владеет consumer-концом ring buffer (внутри
/// RT-колбэка) и аудио-часами (общими с потоком декодирования и UI).
pub struct AudioOutput {
    /// Держится живым: остановка потока происходит при Drop.
    #[allow(dead_code)]
    stream: cpal::Stream,
    pub selected_id: Option<String>,
    pub name: String,
    failed: Arc<AtomicBool>,
    clock: Arc<AudioClock>,
    volume: Arc<VolumeState>,
    /// Счётчик пустых RT-колбэков при играющем (не на паузе) треке —
    /// телеметрия недогрузов кольца; инкрементируется в RT-колбэке (атомик),
    /// читается из UI-потока. Считает только при взведённом `armed` (трек
    /// загружен): тишина до первого трека недогрузом не является.
    underruns: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    viz_enabled: Arc<AtomicBool>,
    viz_consumer: Option<rtrb::Consumer<f32>>,
    pub sample_rate: u32,
    #[allow(dead_code)] // фактическая конфигурация устройства (для диагностики)
    pub channels: u16,
}

impl AudioOutput {
    pub fn devices() -> anyhow::Result<Vec<OutputDevice>> {
        let host = cpal::default_host();
        let mut devices = Vec::new();
        for device in host.output_devices()? {
            let Ok(id) = device.id() else { continue };
            let id = id.to_string();
            let name = device
                .description()
                .map(|d| d.name().to_owned())
                .unwrap_or_else(|_| id.clone());
            devices.push(OutputDevice { id, name });
        }
        Ok(devices)
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Инициализирует cpal (устройство вывода по умолчанию, формат f32,
    /// стерео на 48 кГц или ближайший поддерживаемый) и запускает поток
    /// вывода. Возвращает выход и producer-конец SPSC-кольца для потока
    /// декодирования (производитель всегда пишет interleaved stereo f32
    /// на частоте устройства).
    pub fn open(
        selected_id: Option<String>,
    ) -> anyhow::Result<(Self, rtrb::Producer<OutputFrame>)> {
        let host = cpal::default_host();
        let device = match &selected_id {
            Some(id) => host
                .device_by_id(&id.parse()?)
                .ok_or_else(|| anyhow::anyhow!("выбранное устройство недоступно"))?,
            None => host
                .default_output_device()
                .ok_or_else(|| anyhow::anyhow!("нет устройства аудиовывода по умолчанию"))?,
        };
        let name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "<нет имени>".into());
        tracing::info!(
            target: "audio",
            device = %name,
            "устройство аудиовывода"
        );

        let supported = Self::pick_config(&device)?;
        let sample_rate = supported.sample_rate();
        let channels = supported.channels();
        tracing::info!(target: "audio", sample_rate, channels, "конфигурация аудиовыхода");

        // ~0.5 сек стерео PCM (производитель всегда пишет stereo).
        let capacity = ((sample_rate as f64 * BUFFER_SECONDS) as usize).max(1024);
        let (producer, consumer) = rtrb::RingBuffer::<OutputFrame>::new(capacity);

        let clock = Arc::new(AudioClock::new());
        let volume = Arc::new(VolumeState::default());
        volume.set_volume(1.0);
        let underruns = Arc::new(AtomicU64::new(0));
        let armed = Arc::new(AtomicBool::new(false));

        let (viz_enabled, viz_prod, viz_consumer) =
            crate::audio::visualizer::create_visualizer_channel();
        let cb_viz_enabled = Arc::clone(&viz_enabled);

        let cb_clock = Arc::clone(&clock);
        let cb_volume = Arc::clone(&volume);
        let cb_underruns = Arc::clone(&underruns);
        let cb_armed = Arc::clone(&armed);
        let mut callback = Callback {
            audio: consumer,
            viz: viz_prod,
            gain: 0.0,
            saw_data: false,
            remainder_us: 0.0,
            channels: usize::from(channels).max(1),
            sample_rate,
        };
        let data_callback = move |data: &mut [f32], _info: &cpal::OutputCallbackInfo| {
            if callback.fill(
                data,
                &cb_clock,
                &cb_volume,
                cb_viz_enabled.load(Ordering::Relaxed),
            ) && cb_armed.load(Ordering::Relaxed)
            {
                cb_underruns.fetch_add(1, Ordering::Relaxed);
            }
        };

        let failed = Arc::new(AtomicBool::new(false));
        let cb_failed = Arc::clone(&failed);
        let error_callback = move |err: cpal::Error| {
            if stream_failed(err.kind()) {
                cb_failed.store(true, Ordering::Release);
            }
        };

        let config = StreamConfig {
            channels,
            sample_rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let stream = device.build_output_stream::<f32, _, _>(
            config,
            data_callback,
            error_callback,
            None, // без таймаута: колбэк сам не блокируется
        )?;
        stream.play()?;

        Ok((
            Self {
                stream,
                selected_id,
                name,
                failed,
                clock,
                volume,
                underruns,
                armed,
                viz_enabled,
                viz_consumer: Some(viz_consumer),
                sample_rate,
                channels,
            },
            producer,
        ))
    }

    /// Счётчик недогрузов кольца (для телеметрии из UI-потока).
    pub fn underruns(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.underruns)
    }

    /// Взвести счётчик недогрузов (трек загружен — тишина теперь подозрительна).
    pub fn arm_underruns(&self) {
        self.armed.store(true, Ordering::Relaxed);
    }

    /// Выбор конфигурации: f32, ближе к стерео и 48 кГц. Фактическая
    /// частота возвращается в конфиге — ресемплинг выполняет поток
    /// декодирования до неё.
    fn pick_config(device: &cpal::Device) -> anyhow::Result<cpal::SupportedStreamConfig> {
        let configs = device.supported_output_configs()?;
        let mut best: Option<(u64, cpal::SupportedStreamConfig)> = None;
        for range in configs {
            if range.sample_format() != SampleFormat::F32 {
                continue;
            }
            // Ближайшая к 48 кГц частота в диапазоне устройства.
            let rate = if range.min_sample_rate() <= PREFERRED_RATE
                && PREFERRED_RATE <= range.max_sample_rate()
            {
                PREFERRED_RATE
            } else {
                let lo = u64::from(range.min_sample_rate());
                let hi = u64::from(range.max_sample_rate());
                let target = u64::from(PREFERRED_RATE);
                let nearest = if target.saturating_sub(lo) < hi.saturating_sub(target) {
                    lo
                } else {
                    hi
                };
                u32::try_from(nearest).unwrap_or(PREFERRED_RATE)
            };
            let Some(cfg) = range.try_with_sample_rate(rate) else {
                continue;
            };
            // Приоритет: стерео, затем близость частоты к 48 кГц.
            let ch_penalty = u64::from(cfg.channels().abs_diff(2));
            let rate_penalty = u64::from(rate.abs_diff(PREFERRED_RATE));
            let score = ch_penalty * 1_000_000 + rate_penalty;
            if best.as_ref().is_none_or(|(s, _)| score < *s) {
                best = Some((score, cfg));
            }
        }
        best.map(|(_, cfg)| cfg)
            .ok_or_else(|| anyhow::anyhow!("устройство не поддерживает формат f32"))
    }

    /// Часы воспроизведения (общие с потоком декодирования и UI-потоком).
    pub fn clock(&self) -> Arc<AudioClock> {
        Arc::clone(&self.clock)
    }

    /// Состояние громкости (общее с UI-потоком).
    pub fn volume(&self) -> Arc<VolumeState> {
        Arc::clone(&self.volume)
    }

    pub fn set_visualizer_enabled(&self, val: bool) {
        self.viz_enabled.store(val, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn is_visualizer_enabled(&self) -> bool {
        self.viz_enabled.load(Ordering::Relaxed)
    }

    pub fn take_viz_consumer(&mut self) -> Option<rtrb::Consumer<f32>> {
        self.viz_consumer.take()
    }

    /// Имя устройства вывода по умолчанию (для лога при старте).
    pub fn default_device_name() -> Option<String> {
        let host = cpal::default_host();
        host.default_output_device()
            .and_then(|d| d.description().ok())
            .map(|d| d.name().to_string())
    }
}

#[cfg(test)]
pub(crate) struct TestCallback(Callback);
#[cfg(test)]
impl TestCallback {
    pub(crate) fn new(audio: rtrb::Consumer<OutputFrame>, sample_rate: u32) -> Self {
        let (viz, _) = rtrb::RingBuffer::new(4);
        Self(Callback {
            audio,
            viz,
            gain: 1.0,
            saw_data: false,
            remainder_us: 0.0,
            channels: 2,
            sample_rate,
        })
    }
    pub(crate) fn available_frames(&self) -> usize {
        self.0.audio.slots()
    }
    pub(crate) fn fill(
        &mut self,
        data: &mut [f32],
        clock: &AudioClock,
        volume: &VolumeState,
    ) -> bool {
        self.0.fill(data, clock, volume, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_only_when_the_cpal_stream_is_lost() {
        use cpal::ErrorKind::*;
        for kind in [Xrun, RealtimeDenied, DeviceChanged] {
            assert!(!stream_failed(kind));
        }
        for kind in [
            DeviceNotAvailable,
            StreamInvalidated,
            HostUnavailable,
            BackendError,
        ] {
            assert!(stream_failed(kind));
        }
    }

    fn setup() -> (rtrb::Producer<OutputFrame>, Callback) {
        let (tx, audio) = rtrb::RingBuffer::new(4);
        let (viz, _) = rtrb::RingBuffer::new(4);
        (
            tx,
            Callback {
                audio,
                viz,
                gain: 1.0,
                saw_data: false,
                remainder_us: 0.0,
                channels: 2,
                sample_rate: 48_000,
            },
        )
    }

    #[test]
    fn old_tail_starvation_revokes_pending_and_rejects_late_head() {
        let (mut tx, mut cb) = setup();
        let clock = AudioClock::new();
        let volume = VolumeState::default();
        volume.set_volume(1.0);
        assert!(clock.arm_transition(3));
        tx.push(OutputFrame {
            samples: [1., -1.],
            speed: 1.,
            transition: 0,
        })
        .unwrap();
        let mut out = [0.; 4];
        assert!(cb.fill(&mut out, &clock, &volume, false));
        assert_eq!(out, [1., -1., 0., 0.]);
        assert!(!clock.is_transition_pending(3));
        tx.push(OutputFrame {
            samples: [0.5, -0.5],
            speed: 1.,
            transition: 3,
        })
        .unwrap();
        assert!(cb.fill(&mut out, &clock, &volume, false));
        assert_eq!(out, [0.; 4]);
        assert_eq!(clock.committed_transition(), None);
        assert!(!clock.arm_transition(4));
        let next = clock.invalidate(0);
        clock.request_drain(next);
        cb.fill(&mut out, &clock, &volume, false);
        assert!(clock.arm_transition(5));
    }

    #[test]
    fn successor_is_contiguous_across_wrap_without_gain_or_clock_reset() {
        let volume = VolumeState::default();
        volume.set_volume(0.7);
        let sample = |n: u32, transition| OutputFrame {
            samples: [n as f32 / 10.0, -(n as f32) / 10.0],
            speed: 1.0,
            transition,
        };
        let (mut reference_tx, mut reference) = setup();
        let (mut split_tx, mut split) = setup();
        reference.sample_rate = 44_100;
        split.sample_rate = 44_100;
        let reference_clock = AudioClock::new();
        let split_clock = AudioClock::new();
        for n in 1..=3 {
            reference_tx.push(sample(n, 0)).unwrap();
            split_tx.push(sample(n, 0)).unwrap();
        }
        let mut a = [0.0; 4];
        let mut b = [0.0; 4];
        assert!(!reference.fill(&mut a, &reference_clock, &volume, false));
        assert!(!split.fill(&mut b, &split_clock, &volume, false));
        assert_eq!(a, b);
        assert!(split_clock.arm_transition(17));
        for n in 4..=6 {
            reference_tx.push(sample(n, 0)).unwrap();
            split_tx.push(sample(n, 17)).unwrap();
        }
        let mut a = [0.0; 8];
        let mut b = [0.0; 8];
        assert_eq!(split_clock.committed_transition(), None);
        assert!(!reference.fill(&mut a, &reference_clock, &volume, false));
        assert!(!split.fill(&mut b, &split_clock, &volume, false));
        assert_eq!(a, b);
        assert_eq!(split_clock.committed_transition(), Some((17, 68)));
        assert_eq!(reference_clock.position_us(), split_clock.position_us());
        assert_eq!(split_clock.position_us(), 136);
    }

    #[test]
    fn canceled_successor_is_discarded_without_a_phantom_frame_or_commit() {
        let (mut tx, mut cb) = setup();
        let clock = AudioClock::new();
        let volume = VolumeState::default();
        volume.set_volume(1.0);
        assert!(clock.arm_transition(1));
        tx.push(OutputFrame {
            samples: [9., 9.],
            speed: 1.,
            transition: 1,
        })
        .unwrap();
        assert!(clock.cancel_transition(1));
        assert!(clock.arm_transition(2));
        tx.push(OutputFrame {
            samples: [0.5, -0.5],
            speed: 1.,
            transition: 2,
        })
        .unwrap();
        let mut out = [0.0; 2];
        assert!(!cb.fill(&mut out, &clock, &volume, false));
        assert_eq!(out, [0.5, -0.5]);
        assert_eq!(clock.committed_transition(), Some((2, 0)));
        assert!(!clock.cancel_transition(2));
        let next = clock.invalidate(10_000);
        assert_eq!(clock.committed_transition(), None);
        assert!(!clock.is_transition_pending(2));
        clock.request_drain(next);
        cb.fill(&mut out, &clock, &volume, false);
        assert_eq!(clock.position_us(), 10_000);
    }

    #[test]
    fn partial_starvation_is_distinct_from_known_terminal_padding() {
        let (mut tx, mut cb) = setup();
        let clock = AudioClock::new();
        let volume = VolumeState::default();
        volume.set_volume(1.0);
        let mut data = [1.0; 4];
        tx.push(OutputFrame {
            samples: [1., -1.],
            speed: 1.,
            transition: 0,
        })
        .unwrap();
        assert!(cb.fill(&mut data, &clock, &volume, false));
        assert_eq!(data, [1., -1., 0., 0.]);
        clock.mark_output_terminal(clock.generation());
        tx.push(OutputFrame {
            samples: [1., -1.],
            speed: 1.,
            transition: 0,
        })
        .unwrap();
        assert!(!cb.fill(&mut data, &clock, &volume, false));
        assert!(!cb.fill(&mut data, &clock, &volume, false));
        assert_eq!(data, [0.; 4]);
        clock.clear_output_terminal(clock.generation());
        assert!(cb.fill(&mut data, &clock, &volume, false));
    }

    #[test]
    fn first_samples_after_drain_never_exceed_the_new_level() {
        for (level, muted) in [(0.0, false), (0.5, false), (1.0, false), (1.0, true)] {
            let (mut tx, mut cb) = setup();
            cb.gain = 1.0;
            let clock = AudioClock::new();
            let volume = VolumeState::default();
            let generation = clock.invalidate(0);
            volume.set_volume(level);
            volume.set_muted(muted);
            clock.request_drain(generation);
            let mut data = [1.0; 8];
            cb.fill(&mut data, &clock, &volume, false);
            assert_eq!(data, [0.0; 8]);
            for _ in 0..64 {
                for _ in 0..4 {
                    tx.push(OutputFrame {
                        samples: [1.0, -1.0],
                        speed: 1.0,
                        transition: 0,
                    })
                    .unwrap();
                }
                cb.fill(&mut data, &clock, &volume, false);
                let ceiling = if muted { 0.0 } else { level };
                assert!(data.iter().all(|sample| sample.abs() <= ceiling));
                assert_eq!(data[0] > 0.0, ceiling > 0.0);
            }
        }
    }

    #[test]
    fn callback_drains_only_after_writer_stops_even_when_paused() {
        let (mut tx, mut cb) = setup();
        let clock = AudioClock::new();
        let volume = VolumeState::default();
        volume.set_volume(1.0);
        let mut data = [1.0; 2];
        tx.push(OutputFrame {
            samples: [1.0, -1.0],
            speed: 1.0,
            transition: 0,
        })
        .unwrap();
        let old = clock.invalidate(500_000);
        clock.request_drain(old);
        let new = clock.invalidate(10_000);
        cb.fill(&mut data, &clock, &volume, false);
        assert_eq!(data, [0.0; 2]);
        assert!(!clock.drained(new));
        assert!(!clock.advance_output(old, 42));
        clock.set_paused(true);
        clock.request_drain(new);
        cb.fill(&mut data, &clock, &volume, false);
        assert!(clock.drained(new));
        assert_eq!(tx.slots(), 4);
        assert_eq!(clock.position_us(), 10_000);
        tx.push(OutputFrame {
            samples: [-0.5, 0.5],
            speed: 1.0,
            transition: 0,
        })
        .unwrap();
        cb.fill(&mut data, &clock, &volume, false);
        assert_eq!(tx.slots(), 3);
        clock.set_paused(false);
        cb.fill(&mut data, &clock, &volume, false);
        assert!(data[0] < 0.0 && data[1] > 0.0);
    }

    #[test]
    fn callback_accounts_queued_rates_and_keeps_fractional_time() {
        let (mut tx, mut cb) = setup();
        cb.sample_rate = 44_100;
        let clock = AudioClock::new();
        clock.set_speed(4.0);
        let volume = VolumeState::default();
        volume.set_volume(1.0);
        let mut data = [1.0; 6];
        for _ in 0..441 {
            for speed in [1.0, 0.5] {
                tx.push(OutputFrame {
                    samples: [0.5, -0.5],
                    speed,
                    transition: 0,
                })
                .unwrap();
            }
            assert!(cb.fill(&mut data, &clock, &volume, false));
            assert_eq!(data, [0.5, -0.5, 0.5, -0.5, 0.0, 0.0]);
        }
        assert_eq!(clock.position_us(), 15_000);
        assert!(cb.fill(&mut data, &clock, &volume, false));
        assert_eq!(data, [0.0; 6]);
        assert_eq!(clock.position_us(), 15_000);
    }

    #[test]
    fn volume_state_roundtrip() {
        let v = VolumeState::default();
        v.set_volume(0.5);
        assert!((v.volume() - 0.5).abs() < 1e-6);
        // Вне диапазона ограничивается.
        v.set_volume(2.0);
        assert!((v.volume() - 1.0).abs() < 1e-6);
        v.set_volume(-1.0);
        assert!((v.volume() - 0.0).abs() < 1e-6);
        // Mute — атомарный флаг.
        assert!(!v.muted());
        v.set_muted(true);
        assert!(v.muted());
    }
}
