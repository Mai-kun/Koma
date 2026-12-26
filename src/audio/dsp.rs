//! DSP-модуль аудио: 10-полосный biquad IIR эквалайзер, Preamp, мягкий
//! анти-клиппинг (софт-лимитер) и управление скоростью воспроизведения
//! (WSOLA time-stretch с сохранением высоты тона или ресемплинг).
//!
//! Инвариант: DSP выполняется исключительно в потоке декодирования аудио
//! (`audio-decode`), прямо перед записью в SPSC кольцо `rtrb`. RT-колбэк
//! `cpal` остаётся строго zero-alloc и lock-free.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Частоты 10 полос эквалайзера по стандарту ISO (Гц).
pub const EQ_FREQUENCIES: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

/// Добротность Q для 1-октавных полос.
const EQ_Q: f64 = std::f64::consts::SQRT_2;

/// Пресеты эквалайзера: (имя, preamp dB, [31Hz, 62Hz, 125Hz, 250Hz, 500Hz, 1kHz, 2kHz, 4kHz, 8kHz, 16kHz]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqPreset {
    Flat,
    BassBoost,
    Vocal,
    Rock,
    Electronic,
    Classical,
    Night,
}

impl EqPreset {
    #[allow(dead_code)]
    pub fn name(self) -> &'static str {
        match self {
            Self::Flat => "Плоский (0 dB)",
            Self::BassBoost => "Усиление баса",
            Self::Vocal => "Вокал / Подкаст",
            Self::Rock => "Рок",
            Self::Electronic => "Электроника",
            Self::Classical => "Классика",
            Self::Night => "Ночной (сглаженный)",
        }
    }

    pub fn values(self) -> (f32, [f32; 10]) {
        match self {
            Self::Flat => (0.0, [0.0; 10]),
            Self::BassBoost => (-2.0, [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            Self::Vocal => (0.0, [-2.0, -1.0, 0.0, 2.0, 4.0, 4.0, 3.0, 1.0, 0.0, -1.0]),
            Self::Rock => (-1.0, [4.0, 3.0, 1.0, -1.0, -2.0, -1.0, 1.0, 2.0, 3.0, 4.0]),
            Self::Electronic => (-2.0, [5.0, 4.0, 1.0, 0.0, -1.0, 1.0, 2.0, 3.0, 4.0, 4.0]),
            Self::Classical => (0.0, [3.0, 3.0, 2.0, 1.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0]),
            Self::Night => (
                -1.0,
                [-4.0, -3.0, -1.0, 1.0, 2.0, 2.0, 1.0, 0.0, -2.0, -4.0],
            ),
        }
    }
}

/// Атомарные параметры эквалайзера и скорости (передаются из UI в Decode Thread без блокировок).
#[derive(Debug)]
pub struct DspSharedParams {
    /// Предусиление в dB (-12.0 .. +12.0), f32::to_bits().
    preamp_bits: AtomicU32,
    /// Усиление 10 полос в dB (-12.0 .. +12.0), f32::to_bits().
    bands_bits: [AtomicU32; 10],
    /// Включён ли эквалайзер.
    eq_enabled: AtomicBool,
    /// Скорость воспроизведения (0.25 .. 4.0), f32::to_bits().
    speed_bits: AtomicU32,
    /// Сохранять высоту тона при смене скорости (WSOLA).
    preserve_pitch: AtomicBool,
    /// Предпрослушивание неразрушающих правок (Fade In, Fade Out, Gain).
    edit_preview_active: AtomicBool,
    edit_trim_start: AtomicU32,
    edit_trim_end: AtomicU32,
    edit_fade_in: AtomicU32,
    edit_fade_out: AtomicU32,
    edit_gain: AtomicU32,
    /// Счётчик версий для быстрой проверки обновлений.
    version: AtomicU64,
}

impl Default for DspSharedParams {
    fn default() -> Self {
        Self {
            preamp_bits: AtomicU32::new(0.0_f32.to_bits()),
            bands_bits: [
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
                AtomicU32::new(0.0_f32.to_bits()),
            ],
            eq_enabled: AtomicBool::new(true),
            speed_bits: AtomicU32::new(1.0_f32.to_bits()),
            preserve_pitch: AtomicBool::new(true),
            edit_preview_active: AtomicBool::new(false),
            edit_trim_start: AtomicU32::new(0.0_f32.to_bits()),
            edit_trim_end: AtomicU32::new(0.0_f32.to_bits()),
            edit_fade_in: AtomicU32::new(0.0_f32.to_bits()),
            edit_fade_out: AtomicU32::new(0.0_f32.to_bits()),
            edit_gain: AtomicU32::new(0.0_f32.to_bits()),
            version: AtomicU64::new(1),
        }
    }
}

impl DspSharedParams {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_preamp(&self, db: f32) {
        let clamped = db.clamp(-12.0, 12.0);
        self.preamp_bits.store(clamped.to_bits(), Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn preamp(&self) -> f32 {
        f32::from_bits(self.preamp_bits.load(Ordering::Relaxed))
    }

    pub fn set_band(&self, index: usize, db: f32) {
        if index < 10 {
            let clamped = db.clamp(-12.0, 12.0);
            self.bands_bits[index].store(clamped.to_bits(), Ordering::Relaxed);
            self.version.fetch_add(1, Ordering::Release);
        }
    }

    pub fn band(&self, index: usize) -> f32 {
        if index < 10 {
            f32::from_bits(self.bands_bits[index].load(Ordering::Relaxed))
        } else {
            0.0
        }
    }

    pub fn apply_preset(&self, preset: EqPreset) {
        let (preamp, bands) = preset.values();
        self.preamp_bits.store(preamp.to_bits(), Ordering::Relaxed);
        for (i, &b) in bands.iter().enumerate() {
            self.bands_bits[i].store(b.to_bits(), Ordering::Relaxed);
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn set_eq_enabled(&self, enabled: bool) {
        self.eq_enabled.store(enabled, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn is_eq_enabled(&self) -> bool {
        self.eq_enabled.load(Ordering::Relaxed)
    }

    pub fn set_speed(&self, speed: f32) {
        let clamped = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        self.speed_bits.store(clamped.to_bits(), Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn speed(&self) -> f32 {
        f32::from_bits(self.speed_bits.load(Ordering::Relaxed))
    }

    pub fn set_preserve_pitch(&self, preserve: bool) {
        self.preserve_pitch.store(preserve, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn preserve_pitch(&self) -> bool {
        self.preserve_pitch.load(Ordering::Relaxed)
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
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
        self.edit_trim_start
            .store(trim_start.to_bits(), Ordering::Relaxed);
        self.edit_trim_end
            .store(trim_end.to_bits(), Ordering::Relaxed);
        self.edit_fade_in
            .store(fade_in.to_bits(), Ordering::Relaxed);
        self.edit_fade_out
            .store(fade_out.to_bits(), Ordering::Relaxed);
        self.edit_gain.store(gain_db.to_bits(), Ordering::Relaxed);
        self.edit_preview_active.store(active, Ordering::Release);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn is_edit_preview_active(&self) -> bool {
        self.edit_preview_active.load(Ordering::Acquire)
    }

    pub fn edit_preview_params(&self) -> (f32, f32, f32, f32, f32) {
        (
            f32::from_bits(self.edit_trim_start.load(Ordering::Relaxed)),
            f32::from_bits(self.edit_trim_end.load(Ordering::Relaxed)),
            f32::from_bits(self.edit_fade_in.load(Ordering::Relaxed)),
            f32::from_bits(self.edit_fade_out.load(Ordering::Relaxed)),
            f32::from_bits(self.edit_gain.load(Ordering::Relaxed)),
        )
    }
}

/// Biquad-фильтр (Direct Form II Transposed) для одного аудиоканала.
#[derive(Debug, Clone, Copy, Default)]
pub struct BiquadFilter {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    s1: f32,
    s2: f32,
}

impl BiquadFilter {
    pub fn new() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    /// Сброс внутренних линий задержки (при seek / смене трека).
    pub fn reset_state(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }

    /// Расчёт коэффициентов peaking EQ по формулам Audio EQ Cookbook (Robert Bristow-Johnson).
    pub fn update_peaking(&mut self, f0: f32, fs: u32, gain_db: f32, q: f64) {
        // Если усиление ~0 dB, делаем чистый pass-through
        if gain_db.abs() < 0.01 {
            self.b0 = 1.0;
            self.b1 = 0.0;
            self.b2 = 0.0;
            self.a1 = 0.0;
            self.a2 = 0.0;
            return;
        }

        let fs_f64 = fs as f64;
        let nyquist = fs_f64 * 0.499;
        let f0_clamped = (f0 as f64).clamp(10.0, nyquist);

        let a = 10.0_f64.powf(gain_db as f64 / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f0_clamped / fs_f64;
        let sin_w0 = w0.sin();
        let cos_w0 = w0.cos();
        let alpha = sin_w0 / (2.0 * q);

        let b0_raw = 1.0 + alpha * a;
        let b1_raw = -2.0 * cos_w0;
        let b2_raw = 1.0 - alpha * a;
        let a0_raw = 1.0 + alpha / a;
        let a1_raw = -2.0 * cos_w0;
        let a2_raw = 1.0 - alpha / a;

        let inv_a0 = (1.0 / a0_raw) as f32;
        self.b0 = (b0_raw as f32) * inv_a0;
        self.b1 = (b1_raw as f32) * inv_a0;
        self.b2 = (b2_raw as f32) * inv_a0;
        self.a1 = (a1_raw as f32) * inv_a0;
        self.a2 = (a2_raw as f32) * inv_a0;
    }

    /// Обработка одного сэмпла через Direct Form II Transposed.
    #[inline(always)]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Мягкий анти-клиппинг (софт-лимитер):
/// Для значений |x| <= 0.75 пропускает без изменений (100% прозрачность и линейность).
/// Для |x| > 0.75 плавно сжимает через tanh, гарантируя строгие пределы [-1.0, 1.0]
/// без появления треска и резких высших гармоник клиппинга.
#[inline(always)]
pub fn soft_clip(x: f32) -> f32 {
    const THRESHOLD: f32 = 0.75;
    let abs_x = x.abs();
    if abs_x <= THRESHOLD {
        x
    } else {
        let excess = abs_x - THRESHOLD;
        let compressed = THRESHOLD + (1.0 - THRESHOLD) * (excess / (1.0 - THRESHOLD)).tanh();
        compressed.copysign(x)
    }
}

/// 10-полосный стерео эквалайзер с Preamp и софт-клиппером.
#[derive(Debug)]
pub struct TenBandEqualizer {
    filters_l: [BiquadFilter; 10],
    filters_r: [BiquadFilter; 10],
    preamp_gain: f32,
    sample_rate: u32,
    enabled: bool,
}

impl TenBandEqualizer {
    pub fn new(sample_rate: u32) -> Self {
        let mut eq = Self {
            filters_l: [BiquadFilter::new(); 10],
            filters_r: [BiquadFilter::new(); 10],
            preamp_gain: 1.0,
            sample_rate,
            enabled: true,
        };
        eq.update_coefficients(0.0, &[0.0; 10]);
        eq
    }

    pub fn reset_state(&mut self) {
        for f in &mut self.filters_l {
            f.reset_state();
        }
        for f in &mut self.filters_r {
            f.reset_state();
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32, preamp_db: f32, bands_db: &[f32; 10]) {
        self.sample_rate = sample_rate;
        self.update_coefficients(preamp_db, bands_db);
    }

    pub fn update_coefficients(&mut self, preamp_db: f32, bands_db: &[f32; 10]) {
        self.preamp_gain = 10.0_f32.powf(preamp_db / 20.0);
        for i in 0..10 {
            let freq = EQ_FREQUENCIES[i];
            let gain = bands_db[i];
            self.filters_l[i].update_peaking(freq, self.sample_rate, gain, EQ_Q);
            self.filters_r[i].update_peaking(freq, self.sample_rate, gain, EQ_Q);
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Обработка interleaved стерео сэмплов `[L, R, L, R, ...]` in-place.
    #[allow(clippy::chunks_exact_to_as_chunks)]
    pub fn process_interleaved(&mut self, stereo: &mut [f32]) {
        if !self.enabled && (self.preamp_gain - 1.0).abs() < 0.001 {
            return;
        }

        let gain = self.preamp_gain;
        for chunk in stereo.chunks_exact_mut(2) {
            let mut l = chunk[0] * gain;
            let mut r = chunk[1] * gain;

            if self.enabled {
                for i in 0..10 {
                    l = self.filters_l[i].process(l);
                    r = self.filters_r[i].process(r);
                }
            }

            // Мягкий анти-клиппинг для каждого канала
            chunk[0] = soft_clip(l);
            chunk[1] = soft_clip(r);
        }
    }
}

/// WSOLA Time-Stretch для растяжения/сжатия аудио во времени с сохранением высоты тона.
/// Поддерживает стерео interleaved f32.
#[derive(Debug)]
pub struct WsolaTimeStretch {
    speed: f32,
    _sample_rate: u32,
    window_size: usize,
    hop_s: usize,
    /// Входной буфер для анализа.
    input_buf: Vec<f32>,
    /// Буфер наложения (overlap-add).
    overlap_buf: Vec<f32>,
    /// Таблица окна Хэннинга.
    window: Vec<f32>,
    /// Позиция синтеза.
    analysis_pos: f64,
}

impl WsolaTimeStretch {
    pub fn new(sample_rate: u32) -> Self {
        // ~20-25 мс окно (например 1024 сэмплов на 48 кГц)
        let window_size = if sample_rate >= 44100 { 1024 } else { 512 };
        let hop_s = window_size / 2;

        let mut window = Vec::with_capacity(window_size);
        for i in 0..window_size {
            // Окно Хэннинга
            let v = 0.5
                * (1.0 - (2.0 * std::f64::consts::PI * (i as f64) / (window_size as f64)).cos());
            window.push(v as f32);
        }

        Self {
            speed: 1.0,
            _sample_rate: sample_rate,
            window_size,
            hop_s,
            input_buf: Vec::new(),
            overlap_buf: vec![0.0; window_size * 2], // 2 канала
            window,
            analysis_pos: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.input_buf.clear();
        self.overlap_buf.fill(0.0);
        self.analysis_pos = 0.0;
    }

    pub fn set_speed(&mut self, speed: f32) {
        // Диапазон расширён до 0.25x..4x (видео-режим): окно 1024 сэмпла
        // (~21 мс) сохраняет разборчивость WSOLA на краях; буферы растут
        // пропорционально (на 4x — потребление 2048 кадров за вывод 512,
        // на 0.25x — вывод 512 из 128), переполнения нет.
        self.speed = speed.clamp(0.25, 4.0);
    }

    /// Обработка порции стерео PCM: читает входные сэмплы, выдаёт растянутые/сжатые в `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.speed == 1.0 {
            // На скорости 1.0 — прозрачный сквозной проход без накладных расходов
            if !self.input_buf.is_empty() {
                out.extend_from_slice(&self.input_buf);
                self.reset();
            }
            out.extend_from_slice(input);
            return;
        }

        self.input_buf.extend_from_slice(input);

        let win = self.window_size;
        let hop_s = self.hop_s;
        let hop_a = (hop_s as f64) * (self.speed as f64);
        let max_delta = (hop_s / 4).max(32);

        // Пока во входном буфере достаточно кадров для анализа с дельтой
        // 2 сэмпла на кадр для стерео
        // Wait for the complete search interval *and* analysis hop. At 4x
        // the hop consumes 2048 frames, more than the 1152-frame window.
        loop {
            let target_frame = self.analysis_pos.round() as usize;
            let discard_frames = (self.analysis_pos + hop_a).floor() as usize;
            if self.input_buf.len() / 2 < discard_frames.max(target_frame + win + max_delta) {
                break;
            }

            // Поиск наилучшей фазы (наибольшей похожести формы волны)
            let mut best_delta = 0isize;
            let mut best_corr = -1.0e12_f32;

            let search_min = -(max_delta as isize);
            let search_max = max_delta as isize;

            let prev_start = hop_s * 2; // вторая половина предыдущего окна
            // Match on the stronger channel. Silence on the left would
            // otherwise make every phase score identical for right-only audio.
            // Keep a single displacement for both channels to preserve stereo.
            let mut energy = [0.0_f32; 2];
            for frame in self.overlap_buf[prev_start..]
                .as_chunks::<2>()
                .0
                .iter()
                .step_by(4)
            {
                energy[0] += frame[0] * frame[0];
                energy[1] += frame[1] * frame[1];
            }
            let channel = usize::from(energy[1] > energy[0]);
            for delta in (search_min..=search_max).step_by(2) {
                let cand_frame = (target_frame as isize + delta).max(0) as usize;
                if cand_frame + win > self.input_buf.len() / 2 {
                    continue;
                }

                let mut corr = 0.0_f32;
                let cand_base = cand_frame * 2 + channel;
                for i in (0..hop_s).step_by(4) {
                    let s_prev = self.overlap_buf[prev_start + i * 2 + channel];
                    let s_cand = self.input_buf[cand_base + i * 2];
                    corr += s_prev * s_cand;
                }

                if corr > best_corr {
                    best_corr = corr;
                    best_delta = delta;
                }
            }

            let opt_frame = (target_frame as isize + best_delta).max(0) as usize;
            let opt_base = opt_frame * 2;

            // Сдвигаем overlap_buf влево на hop_s кадров
            let shift_len = (win - hop_s) * 2;
            self.overlap_buf.copy_within(hop_s * 2..win * 2, 0);
            self.overlap_buf[shift_len..win * 2].fill(0.0);

            // Накладываем с окном новый блок
            for i in 0..win {
                let w = self.window[i];
                let in_l = self.input_buf[opt_base + i * 2];
                let in_r = self.input_buf[opt_base + i * 2 + 1];
                self.overlap_buf[i * 2] += in_l * w;
                self.overlap_buf[i * 2 + 1] += in_r * w;
            }

            out.extend_from_slice(&self.overlap_buf[..hop_s * 2]);
            self.input_buf.drain(..discard_frames * 2);
            self.analysis_pos += hop_a - discard_frames as f64;
        }
    }

    fn finish(&mut self, out: &mut Vec<f32>) {
        let remaining = (self.input_buf.len() / 2) as f64 - self.analysis_pos;
        let frames = (remaining / f64::from(self.speed)).round() as usize;
        if frames > 0 {
            let end = out.len() + frames * 2;
            self.input_buf
                .resize(self.input_buf.len() + 4 * self.window_size, 0.0);
            self.process(&[], out);
            out.truncate(end);
        }
        self.reset();
    }
}

/// Простой линейный ресемплер для смены скорости без сохранения высоты тона.
#[derive(Debug)]
pub struct ResampleTimeStretch {
    speed: f32,
    pos: f64,
    prev: Option<[f32; 2]>,
}

impl ResampleTimeStretch {
    pub fn new() -> Self {
        Self {
            speed: 1.0,
            pos: 0.0,
            prev: None,
        }
    }

    pub fn reset(&mut self) {
        self.pos = 0.0;
        self.prev = None;
    }

    pub fn set_speed(&mut self, speed: f32) {
        self.speed = speed.clamp(0.25, 4.0);
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.speed == 1.0 && self.prev.is_none() {
            out.extend_from_slice(input);
            return;
        }
        for &frame in input.as_chunks::<2>().0 {
            let Some(prev) = self.prev.replace(frame) else {
                continue;
            };
            while self.pos < 1.0 {
                for ch in 0..2 {
                    out.push(prev[ch] + (frame[ch] - prev[ch]) * self.pos as f32);
                }
                self.pos += f64::from(self.speed);
            }
            self.pos -= 1.0;
        }
    }

    fn finish(&mut self, out: &mut Vec<f32>) {
        if let Some(last) = self.prev {
            self.process(&last, out);
        }
        self.reset();
    }
}

/// Полный DSP-процессор для потока декодирования:
/// Speed (WSOLA/Resample) -> Preamp -> 10-band EQ -> Soft Limiter.
#[derive(Debug)]
pub struct DspProcessor {
    eq: TenBandEqualizer,
    wsola: WsolaTimeStretch,
    resampler: ResampleTimeStretch,
    speed_buf: Vec<f32>,
    sample_rate: u32,
    playback_frame: f64,
    preserve_pitch: bool,
    last_version: u64,
}

impl DspProcessor {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            eq: TenBandEqualizer::new(sample_rate),
            wsola: WsolaTimeStretch::new(sample_rate),
            resampler: ResampleTimeStretch::new(),
            speed_buf: Vec::new(),
            sample_rate,
            playback_frame: 0.0,
            preserve_pitch: true,
            last_version: 0,
        }
    }

    pub fn reset(&mut self) {
        self.eq.reset_state();
        self.wsola.reset();
        self.resampler.reset();
        self.speed_buf.clear();
        self.playback_frame = 0.0;
    }

    pub fn reset_playback_pos(&mut self, pos_us: u64) {
        self.playback_frame = pos_us as f64 * self.sample_rate as f64 / 1_000_000.0;
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32, shared: &DspSharedParams) {
        self.sample_rate = sample_rate;
        self.wsola = WsolaTimeStretch::new(sample_rate);
        self.resampler.reset();
        self.sync_params(shared, true);
        self.eq
            .set_sample_rate(sample_rate, shared.preamp(), &self.read_bands(shared));
    }

    fn read_bands(&self, shared: &DspSharedParams) -> [f32; 10] {
        let mut bands = [0.0; 10];
        for (i, b) in bands.iter_mut().enumerate() {
            *b = shared.band(i);
        }
        bands
    }

    pub fn sync_params(&mut self, shared: &DspSharedParams, force: bool) {
        let ver = shared.version();
        if ver != self.last_version || force {
            self.last_version = ver;
            let preamp = shared.preamp();
            let bands = self.read_bands(shared);
            self.eq.update_coefficients(preamp, &bands);
            self.eq.set_enabled(shared.is_eq_enabled());

            let speed = shared.speed();
            self.wsola.set_speed(speed);
            self.resampler.set_speed(speed);
        }
    }

    /// Обработать пакет PCM: сначала меняется скорость (WSOLA/ресемплинг),
    /// затем применяется эквалайзер и мягкий лимитер. Результат пишется в `out`.
    pub fn process_packet(&mut self, input: &[f32], out: &mut Vec<f32>, shared: &DspSharedParams) {
        self.sync_params(shared, false);

        self.speed_buf.clear();
        let preserve_pitch = shared.preserve_pitch();
        if self.preserve_pitch != preserve_pitch {
            self.finish_stretch();
            self.preserve_pitch = preserve_pitch;
        }
        if self.preserve_pitch {
            self.wsola.process(input, &mut self.speed_buf);
        } else {
            self.resampler.process(input, &mut self.speed_buf);
        }

        self.apply_effects(out, shared);
    }

    pub fn speed(&self) -> f32 {
        self.wsola.speed
    }

    fn finish_stretch(&mut self) {
        if self.preserve_pitch {
            self.wsola.finish(&mut self.speed_buf);
        } else {
            self.resampler.finish(&mut self.speed_buf);
        }
    }

    pub fn finish(&mut self, out: &mut Vec<f32>, shared: &DspSharedParams) {
        self.speed_buf.clear();
        self.finish_stretch();
        self.apply_effects(out, shared);
    }

    fn apply_effects(&mut self, out: &mut Vec<f32>, shared: &DspSharedParams) {
        let speed = f64::from(self.speed());
        self.eq.process_interleaved(&mut self.speed_buf);

        if shared.is_edit_preview_active() {
            let (trim_start, trim_end, fade_in, fade_out, gain_db) = shared.edit_preview_params();
            let gain_linear = 10.0_f32.powf(gain_db / 20.0);
            let total_dur = (trim_end - trim_start).max(0.01);
            let ch = 2usize;
            let frames = self.speed_buf.len() / ch;
            for f in 0..frames {
                let mut factor = gain_linear;
                let t_rel = ((self.playback_frame + f as f64 * speed) as f32
                    / self.sample_rate as f32)
                    - trim_start;
                if t_rel >= 0.0 {
                    if fade_in > 0.0 && t_rel < fade_in {
                        factor *= t_rel / fade_in;
                    }
                    if fade_out > 0.0 && total_dur - t_rel < fade_out {
                        factor *= ((total_dur - t_rel) / fade_out).max(0.0);
                    }
                }
                let base = f * ch;
                self.speed_buf[base] = soft_clip(self.speed_buf[base] * factor);
                self.speed_buf[base + 1] = soft_clip(self.speed_buf[base + 1] * factor);
            }
        }

        let frames_out = self.speed_buf.len() / 2;
        self.playback_frame += frames_out as f64 * speed;

        out.extend_from_slice(&self.speed_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pitch_and_duration_survive_right_only_stereo_at_video_rates() {
        let shared = DspSharedParams::new();
        // 480 Hz, one second. A fixed phase offset is audible for this tone
        // because a 512-frame synthesis hop spans 5.12 periods.
        let input: Vec<f32> = (0..48_000)
            .flat_map(|i| {
                [
                    0.0,
                    0.4 * (std::f32::consts::TAU * (i % 100) as f32 / 100.0).sin(),
                ]
            })
            .collect();
        for rate in [0.25, 0.5, 1.0, 1.5, 2.0, 4.0] {
            shared.set_speed(rate);
            let mut dsp = DspProcessor::new(48_000);
            let mut out = Vec::new();
            for packet in input.chunks(2 * 960) {
                dsp.process_packet(packet, &mut out, &shared);
            }
            dsp.finish(&mut out, &shared);
            assert_eq!(dsp.speed(), rate);
            let frames = out.len() / 2;
            assert!(frames.abs_diff((48_000.0 / rate) as usize) <= 1);
            assert!(
                out.as_chunks::<2>()
                    .0
                    .iter()
                    .all(|p| p[0] == 0.0 && p[1].is_finite())
            );
            // Exclude the overlap fade-in and EOF padding.
            let interior = &out[2048..out.len() - 2048];
            let crossings = interior
                .windows(4)
                .step_by(2)
                .filter(|p| p[1] <= 0.0 && p[3] > 0.0)
                .count();
            let hz = crossings as f32 * 96_000.0 / interior.len() as f32;
            assert!((hz - 480.0).abs() < 7.0, "{rate}x produced {hz} Hz");
        }
    }

    #[test]
    fn speed_survives_reload_and_packet_boundaries() {
        let shared = DspSharedParams::new();
        let input: Vec<f32> = (0..32_768).map(|i| (i as f32 * 0.07).sin()).collect();
        let mut dsp = DspProcessor::new(48_000);
        for preserve in [true, false] {
            shared.set_preserve_pitch(preserve);
            for speed in [0.25, 1.5, 2.0, 4.0] {
                shared.set_speed(speed);
                let mut process = |chunk| {
                    dsp.reset();
                    dsp.set_sample_rate(48_000, &shared);
                    let mut out = Vec::new();
                    for packet in input.chunks(chunk) {
                        dsp.process_packet(packet, &mut out, &shared);
                    }
                    dsp.finish(&mut out, &shared);
                    out
                };
                let whole = process(input.len());
                let chunked = process(514);
                assert!(whole == chunked, "chunking at {speed} preserve={preserve}");
                let expected = (input.len() as f32 / speed) as usize;
                assert!(
                    whole.len().abs_diff(expected) <= 2,
                    "speed {speed} expected {expected} got {}",
                    whole.len()
                );
            }
        }
    }

    #[test]
    fn test_soft_clip_linear_region() {
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.75), -0.75);
    }

    #[test]
    fn test_soft_clip_saturation() {
        // Сигнал с перегрузом +12 dB (x4.0) мягко сжимается и строго не превышает 1.0
        let c = soft_clip(4.0);
        assert!(c > 0.75 && c <= 1.0, "c was {c}");
        let c_neg = soft_clip(-4.0);
        assert!((-1.0..=-0.75).contains(&c_neg), "c_neg was {c_neg}");
        assert!(!c.is_nan() && !c.is_infinite());
    }

    #[test]
    fn test_biquad_peaking_unity_at_0db() {
        let mut filter = BiquadFilter::new();
        filter.update_peaking(1000.0, 48000, 0.0, 1.414);
        let out = filter.process(0.5);
        assert!((out - 0.5).abs() < 1e-4, "out was {out}");
    }

    #[test]
    fn test_biquad_peaking_boost_and_cut() {
        let mut boost = BiquadFilter::new();
        boost.update_peaking(1000.0, 48000, 12.0, 1.414);

        let mut cut = BiquadFilter::new();
        cut.update_peaking(1000.0, 48000, -12.0, 1.414);

        // Синусоида на 1000 Гц должна усиливаться в boost и ослабляться в cut
        let mut max_boost = 0.0_f32;
        let mut max_cut = 0.0_f32;
        for i in 0..480 {
            let t = i as f32 / 48000.0;
            let x = (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 0.1;
            let y_b = boost.process(x);
            let y_c = cut.process(x);
            if i > 100 {
                max_boost = max_boost.max(y_b.abs());
                max_cut = max_cut.max(y_c.abs());
            }
        }
        assert!(max_boost > 0.25, "max_boost was {max_boost}");
        assert!(max_cut < 0.05, "max_cut was {max_cut}");
    }

    #[test]
    fn test_equalizer_no_nan_or_inf() {
        let mut eq = TenBandEqualizer::new(48000);
        eq.update_coefficients(6.0, &[12.0; 10]); // экстремальный буст +12dB по всем полосам

        let mut stereo = vec![0.5f32; 1024];
        eq.process_interleaved(&mut stereo);

        for &s in &stereo {
            assert!(!s.is_nan());
            assert!(!s.is_infinite());
            assert!(s.abs() <= 1.0, "sample exceeded 1.0: {s}");
        }
    }

    #[test]
    fn test_wsola_speed_scale() {
        let mut wsola = WsolaTimeStretch::new(48000);
        wsola.set_speed(1.5);

        // Подаём 48000 сэмплов (1 секунда стерео)
        let input = vec![0.2f32; 48000 * 2];
        let mut out = Vec::new();
        wsola.process(&input, &mut out);

        // При скорости 1.5 длина должна быть примерно 1.0 / 1.5 = 0.67 от входа
        let ratio = (out.len() as f32) / (input.len() as f32);
        assert!((ratio - (1.0 / 1.5)).abs() < 0.15, "ratio was {ratio}");
    }

    #[test]
    fn test_resampler_speed_scale() {
        let mut resampler = ResampleTimeStretch::new();
        resampler.set_speed(2.0);

        let input = vec![0.3f32; 1000 * 2];
        let mut out = Vec::new();
        resampler.process(&input, &mut out);

        let ratio = (out.len() as f32) / (input.len() as f32);
        assert!((ratio - 0.5).abs() < 0.05, "ratio was {ratio}");
    }
}
