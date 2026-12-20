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

/// Выходной аудиопоток cpal. Владеет consumer-концом ring buffer (внутри
/// RT-колбэка) и аудио-часами (общими с потоком декодирования и UI).
pub struct AudioOutput {
    /// Держится живым: остановка потока происходит при Drop.
    #[allow(dead_code)]
    stream: cpal::Stream,
    clock: Arc<AudioClock>,
    volume: Arc<VolumeState>,
    /// Запрос осушения кольца (seek/стоп): RT-колбэк вычитывает и выбрасывает
    /// всё, что в нём осталось.
    clear_flag: Arc<AtomicBool>,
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
    /// Инициализирует cpal (устройство вывода по умолчанию, формат f32,
    /// стерео на 48 кГц или ближайший поддерживаемый) и запускает поток
    /// вывода. Возвращает выход и producer-конец SPSC-кольца для потока
    /// декодирования (производитель всегда пишет interleaved stereo f32
    /// на частоте устройства).
    pub fn new() -> anyhow::Result<(Self, rtrb::Producer<f32>)> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow::anyhow!("нет устройства аудиовывода по умолчанию"))?;
        let device_name = device.description().map(|d| d.name().to_string());
        tracing::info!(
            target: "audio",
            device = device_name.as_deref().unwrap_or("<нет имени>"),
            "устройство аудиовывода"
        );

        let supported = Self::pick_config(&device)?;
        let sample_rate = supported.sample_rate();
        let channels = supported.channels();
        tracing::info!(target: "audio", sample_rate, channels, "конфигурация аудиовыхода");

        // ~0.5 сек стерео PCM (производитель всегда пишет stereo).
        let capacity = ((sample_rate as f64 * BUFFER_SECONDS) as usize * 2).max(2048);
        let (producer, mut consumer) = rtrb::RingBuffer::<f32>::new(capacity);

        let clock = Arc::new(AudioClock::new());
        let volume = Arc::new(VolumeState::default());
        volume.set_volume(1.0);
        let clear_flag = Arc::new(AtomicBool::new(false));
        let underruns = Arc::new(AtomicU64::new(0));
        let armed = Arc::new(AtomicBool::new(false));

        let (viz_enabled, mut viz_prod, viz_consumer) =
            crate::audio::visualizer::create_visualizer_channel();
        let cb_viz_enabled = Arc::clone(&viz_enabled);

        let cb_clock = Arc::clone(&clock);
        let cb_volume = Arc::clone(&volume);
        let cb_clear = Arc::clone(&clear_flag);
        let cb_underruns = Arc::clone(&underruns);
        let cb_armed = Arc::clone(&armed);
        let cb_rate = sample_rate;
        let cb_channels = channels as usize;

        // Локальный (в колбэке) сглаженный гейн + признак «кольцо уже
        // наполнялось»: тишина до первого PCM недогрузом не является
        // (трек ещё загружается), тишина ПОСЛЕ начала звучания — является.
        let mut gain = 0.0_f32;
        let mut saw_data = false;
        let data_callback = move |data: &mut [f32], _info: &cpal::OutputCallbackInfo| {
            let ch = cb_channels.max(1);
            let frames = data.len() / ch;

            // Seek/стоп: мгновенно осушаем кольцо — без аллокаций и блокировок.
            if cb_clear.load(Ordering::Relaxed) {
                cb_clear.store(false, Ordering::Relaxed);
                let avail = consumer.slots();
                if avail > 0
                    && let Ok(chunk) = consumer.read_chunk(avail)
                {
                    chunk.commit_all();
                }
            }

            let paused = cb_clock.is_paused();
            let target = if paused || cb_volume.muted() {
                0.0
            } else {
                cb_volume.volume()
            };

            // Число записанных стерео-сэмплов (пары L/R); 0 — тишина/пауза.
            let mut stereo_written = 0usize;
            if !paused {
                // rtrb::read_chunk требует РОВНО n сэмплов (TooFewItems иначе),
                // поэтому читаем ровно столько, сколько есть в кольце — иначе
                // хвост меньше периода никогда не будет вычитан и EOS не
                // наступит.
                let want = consumer.slots().min(frames * 2);
                if want > 0
                    && let Ok(chunk) = consumer.read_chunk(want)
                {
                    let (a, b) = chunk.as_slices();
                    let total = a.len() + b.len();
                    let get = |i: usize| -> f32 { if i < a.len() { a[i] } else { b[i - a.len()] } };
                    let mut src = 0usize; // индекс стерео-сэмпла
                    for frame in 0..frames {
                        if src + 1 >= total {
                            break; // буфер иссяк — остаток кадра тишина
                        }
                        let l = get(src);
                        let r = get(src + 1);
                        src += 2;
                        // Плавный гейн — без щелчков на паузе/громкости.
                        gain += (target - gain) * GAIN_STEP;
                        let base = frame * ch;
                        let out_l = l * gain;
                        let out_r = r * gain;
                        if cb_viz_enabled.load(Ordering::Relaxed) {
                            let _ = viz_prod.push((out_l + out_r) * 0.5);
                        }
                        for (c, out) in data[base..base + ch].iter_mut().enumerate() {
                            *out = match c {
                                0 => out_l,
                                1 => out_r,
                                // Стерео-источник на многоканальном устройстве:
                                // остальные каналы молчат.
                                _ => 0.0,
                            };
                        }
                    }
                    stereo_written = src;
                    // Коммитим всё прочитанное: нечётный хвост (одиночный сэмпл
                    // от частичной записи пакета) выбрасывается — иначе он
                    // навсегда застрянет в кольце и EOS никогда не наступит.
                    chunk.commit_all();
                } // кольцо пусто — тишина ниже
            }

            // Остаток буфера (пауза или кольцо опустело) — тишина.
            let silent_from = (stereo_written / 2) * ch;
            if silent_from < data.len() {
                data[silent_from..].fill(0.0);
            }

            // Часы: двигаем только по фактически поданным кадрам; на паузе
            // позиция не меняется.
            let frames_written = u64::try_from(stereo_written / 2).unwrap_or(0);
            cb_clock.add_samples_played(frames_written, cb_rate);

            // Телеметрия недогрузов (атомик — RT-безопасно): трек уже звучал,
            // а кольцо опустело — производитель не успел. Тишина до первого
            // PCM (загрузка трека) недогрузом не считается.
            if stereo_written > 0 {
                saw_data = true;
            } else if saw_data && !paused && cb_armed.load(Ordering::Relaxed) {
                cb_underruns.fetch_add(1, Ordering::Relaxed);
            }

            // Латентность часов: остаток кольца сюда подавать НЕЛЬЗЯ. Сырая
            // позиция часов считает сэмплы, ВЫЧИТАННЫЕ из кольца (уходящие в
            // устройство); вычитание его заполнения учитывало бы одни и те же
            // сэмплы дважды: при недогрузе позиция ускакала бы вперёд, при
            // повторном наполнении кольца ОТКАТЫВАЛАСЬ НАЗАД на его объём
            // (видимые «отмотки» видео и замирания). Устройственная
            // буферизация (~один период колбэка) постоянна и мала — 0.
            cb_clock.set_latency_us(0);
        };

        let error_callback = move |err: cpal::Error| {
            tracing::warn!(target: "audio", error = %err, "ошибка аудиопотока cpal");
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
                clock,
                volume,
                clear_flag,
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

    /// Флаг осушения кольца: ставится UI/потоком декодирования (seek, смена
    /// трека), сбрасывается RT-колбэком после осушения.
    pub fn clear_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.clear_flag)
    }

    /// Запросить осушение кольца (seek/замена трека): RT-колбэк вычитает всё
    /// содержимое при ближайшем вызове (мгновенная очистка без щелчков).
    /// Используется потоком декодирования через `clear_flag()`.
    #[allow(dead_code)]
    pub fn request_clear(&self) {
        self.clear_flag.store(true, Ordering::Relaxed);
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
mod tests {
    use super::*;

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
