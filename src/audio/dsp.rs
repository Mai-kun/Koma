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
    selection_only: AtomicBool,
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
            selection_only: AtomicBool::new(false),
            edit_trim_start: AtomicU32::new(0.0_f32.to_bits()),
            edit_trim_end: AtomicU32::new(0.0_f32.to_bits()),
            edit_fade_in: AtomicU32::new(0.0_f32.to_bits()),
            edit_fade_out: AtomicU32::new(0.0_f32.to_bits()),
            edit_gain: AtomicU32::new(0.0_f32.to_bits()),
            version: AtomicU64::new(1),
        }
    }
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

impl DspSharedParams {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Capture on the UI thread before dispatch. Export applies its own edits once.
    pub fn export_snapshot(&self) -> Arc<Self> {
        let snapshot = Self::new();
        snapshot.set_eq_enabled(self.is_eq_enabled());
        snapshot.set_preamp(self.preamp());
        for i in 0..EQ_FREQUENCIES.len() {
            snapshot.set_band(i, self.band(i));
        }
        snapshot.set_speed(self.speed());
        snapshot.set_preserve_pitch(self.preserve_pitch());
        snapshot
    }

    pub fn set_preamp(&self, db: f32) {
        let clamped = finite_or_zero(db).clamp(-12.0, 12.0);
        self.preamp_bits.store(clamped.to_bits(), Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn preamp(&self) -> f32 {
        f32::from_bits(self.preamp_bits.load(Ordering::Relaxed))
    }

    pub fn set_band(&self, index: usize, db: f32) {
        if index < 10 {
            let clamped = finite_or_zero(db).clamp(-12.0, 12.0);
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

    pub fn set_selection_only(&self, enabled: bool) {
        self.selection_only.store(enabled, Ordering::Release);
    }

    pub fn selection_only(&self) -> bool {
        self.selection_only.load(Ordering::Acquire)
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
        self.edit_trim_start.store(
            finite_or_zero(trim_start).max(0.0).to_bits(),
            Ordering::Relaxed,
        );
        self.edit_trim_end.store(
            finite_or_zero(trim_end).max(0.0).to_bits(),
            Ordering::Relaxed,
        );
        self.edit_fade_in.store(
            finite_or_zero(fade_in).max(0.0).to_bits(),
            Ordering::Relaxed,
        );
        self.edit_fade_out.store(
            finite_or_zero(fade_out).max(0.0).to_bits(),
            Ordering::Relaxed,
        );
        self.edit_gain.store(
            finite_or_zero(gain_db).clamp(-24.0, 24.0).to_bits(),
            Ordering::Relaxed,
        );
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
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    s1: f64,
    s2: f64,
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

    /// Расчёт коэффициентов peaking EQ по формулам Audio EQ Cookbook (Robert Bristow-Johnson).
    pub fn update_peaking(&mut self, f0: f32, fs: u32, gain_db: f32, q: f64) {
        // A band above Nyquist cannot be represented. Moving multiple bands
        // onto the same frequency would stack their gains at the cutoff.
        if !f0.is_finite()
            || f0 <= 0.0
            || f0 >= fs as f32 * 0.5
            || !gain_db.is_finite()
            || gain_db.abs() < 0.01
            || !q.is_finite()
            || q <= 0.0
        {
            *self = Self::new();
            return;
        }

        // Keep coefficients and delay lines in f64 for bass at high sample rates.
        let a = 10.0_f64.powf(f64::from(gain_db.clamp(-12.0, 12.0)) / 40.0);
        let w0 = std::f64::consts::TAU * f64::from(f0) / f64::from(fs);
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha / a;
        self.b0 = (1.0 + alpha * a) / a0;
        self.b1 = -2.0 * w0.cos() / a0;
        self.b2 = (1.0 - alpha * a) / a0;
        self.a1 = self.b1;
        self.a2 = (1.0 - alpha / a) / a0;
    }

    #[inline(always)]
    pub fn process(&mut self, x: f32) -> f32 {
        let x = f64::from(finite_or_zero(x));
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y as f32
    }
}

/// Мягкий анти-клиппинг (софт-лимитер):
/// Для значений |x| <= 0.75 пропускает без изменений (100% прозрачность и линейность).
/// Для |x| > 0.75 плавно сжимает через tanh, гарантируя строгие пределы [-1.0, 1.0]
/// без появления треска и резких высших гармоник клиппинга.
#[inline(always)]
pub fn soft_clip(x: f32) -> f32 {
    const THRESHOLD: f32 = 0.75;
    let x = finite_or_zero(x);
    let abs_x = x.abs();
    if abs_x <= THRESHOLD {
        x
    } else {
        let excess = abs_x - THRESHOLD;
        let compressed = THRESHOLD + (1.0 - THRESHOLD) * (excess / (1.0 - THRESHOLD)).tanh();
        compressed.copysign(x)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct EqSettings {
    preamp_db: f32,
    bands: [f32; 10],
    enabled: bool,
}

#[derive(Debug)]
struct EqBank {
    gain: f32,
    filters: [[BiquadFilter; 2]; 10],
    active: usize,
    enabled: bool,
}

impl EqBank {
    fn new(rate: u32, settings: EqSettings) -> Self {
        let mut filters = [[BiquadFilter::new(); 2]; 10];
        let mut active = 0;
        for (freq, db) in EQ_FREQUENCIES.into_iter().zip(settings.bands) {
            if db.abs() >= 0.01 && freq < rate as f32 * 0.5 {
                let mut filter = BiquadFilter::new();
                filter.update_peaking(freq, rate, db, EQ_Q);
                filters[active] = [filter; 2];
                active += 1;
            }
        }
        Self {
            gain: 10.0_f32.powf(settings.preamp_db / 20.0),
            filters,
            active,
            enabled: settings.enabled,
        }
    }

    fn process(&mut self, input: [f32; 2]) -> [f32; 2] {
        if !self.enabled {
            return input.map(|v| v.clamp(-1.0, 1.0));
        }
        let mut frame = input.map(|v| v * self.gain);
        for pair in &mut self.filters[..self.active] {
            frame[0] = pair[0].process(frame[0]);
            frame[1] = pair[1].process(frame[1]);
        }
        frame.map(soft_clip)
    }
}

/// Crossfade complete stereo banks over 5 ms. A seek or a new export starts
/// directly at the requested settings. Faster slider changes coalesce.
#[derive(Debug)]
pub struct TenBandEqualizer {
    sample_rate: u32,
    requested: EqSettings,
    applied: Option<EqSettings>,
    current: EqBank,
    previous: Option<EqBank>,
    remaining: u32,
}

impl TenBandEqualizer {
    pub fn new(sample_rate: u32) -> Self {
        let requested = EqSettings {
            preamp_db: 0.0,
            bands: [0.0; 10],
            enabled: true,
        };
        Self {
            sample_rate,
            requested,
            applied: None,
            current: EqBank::new(sample_rate, requested),
            previous: None,
            remaining: 0,
        }
    }

    pub fn reset_state(&mut self) {
        self.applied = None;
        self.previous = None;
        self.remaining = 0;
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32, preamp_db: f32, bands_db: &[f32; 10]) {
        self.sample_rate = sample_rate;
        self.reset_state();
        self.update_coefficients(preamp_db, bands_db);
    }

    pub fn update_coefficients(&mut self, preamp_db: f32, bands_db: &[f32; 10]) {
        self.requested.preamp_db = finite_or_zero(preamp_db).clamp(-12.0, 12.0);
        self.requested.bands = bands_db.map(finite_or_zero);
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.requested.enabled = enabled;
    }

    pub fn process_interleaved(&mut self, stereo: &mut [f32]) {
        let fade_frames = (self.sample_rate / 200).max(1);
        let mut frames = stereo.as_chunks_mut::<2>().0;
        while !frames.is_empty() {
            if self.previous.is_none() && self.applied != Some(self.requested) {
                let next = EqBank::new(self.sample_rate, self.requested);
                let old = std::mem::replace(&mut self.current, next);
                if self.applied.replace(self.requested).is_some() {
                    self.previous = Some(old);
                    self.remaining = fade_frames;
                }
            }
            let Some(previous) = &mut self.previous else {
                for frame in frames {
                    *frame = self.current.process(frame.map(finite_or_zero));
                }
                return;
            };
            let count = frames.len().min(self.remaining as usize);
            let (transition, rest) = frames.split_at_mut(count);
            for frame in transition {
                let input = frame.map(finite_or_zero);
                let old = previous.process(input);
                let new = self.current.process(input);
                self.remaining -= 1;
                let weight = self.remaining as f32 / fade_frames as f32;
                for ch in 0..2 {
                    frame[ch] = old[ch] * weight + new[ch] * (1.0 - weight);
                }
            }
            if self.remaining == 0 {
                self.previous = None;
            }
            frames = rest;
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
    // The overlap search advances by two frames. Preserve the first
    // clamped candidate and the original grid, skipping repeated zeros.
    fn candidates(target: usize, radius: usize) -> impl Iterator<Item = usize> {
        let first = radius.saturating_sub(target) / 2 * 2;
        (first..=2 * radius)
            .step_by(2)
            .map(move |i| (target + i).saturating_sub(radius))
    }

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
            let mut opt_frame = target_frame;
            let mut best_corr = -1.0e12_f32;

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
            for cand_frame in Self::candidates(target_frame, max_delta) {
                let mut corr = 0.0_f32;
                let cand_base = cand_frame * 2 + channel;
                for i in (0..hop_s).step_by(4) {
                    let s_prev = self.overlap_buf[prev_start + i * 2 + channel];
                    let s_cand = self.input_buf[cand_base + i * 2];
                    corr += s_prev * s_cand;
                }

                if corr > best_corr {
                    best_corr = corr;
                    opt_frame = cand_frame;
                }
            }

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
/// Edit -> Speed (WSOLA/Resample) -> Preamp -> 10-band EQ -> Soft Limiter.
#[derive(Debug)]
pub struct DspProcessor {
    eq: TenBandEqualizer,
    wsola: WsolaTimeStretch,
    resampler: ResampleTimeStretch,
    speed_buf: Vec<f32>,
    sample_rate: u32,
    playback_frame: u64,
    preview_buf: Vec<f32>,
    preview_gain: Option<f32>,
    preview_target: f32,
    preview_remaining: u32,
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
            playback_frame: 0,
            preview_buf: Vec::new(),
            preview_gain: None,
            preview_target: 1.0,
            preview_remaining: 0,
            preserve_pitch: true,
            last_version: 0,
        }
    }

    pub fn reset(&mut self) {
        self.eq.reset_state();
        self.wsola.reset();
        self.resampler.reset();
        self.speed_buf.clear();
        self.playback_frame = 0;
        self.preview_gain = None;
        self.preview_remaining = 0;
    }

    pub fn reset_playback_pos(&mut self, pos_us: u64) {
        self.playback_frame =
            (pos_us as f64 * self.sample_rate as f64 / 1_000_000.0).round() as u64;
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32, shared: &DspSharedParams) {
        self.sample_rate = sample_rate;
        self.preview_gain = None;
        self.preview_remaining = 0;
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

    /// Обработать пакет PCM: после правок меняется скорость (WSOLA/ресемплинг),
    /// затем применяется эквалайзер и мягкий лимитер. Результат пишется в `out`.
    pub fn process_packet(&mut self, input: &[f32], out: &mut Vec<f32>, shared: &DspSharedParams) {
        self.sync_params(shared, false);

        self.speed_buf.clear();
        let preserve_pitch = shared.preserve_pitch();
        if self.preserve_pitch != preserve_pitch {
            self.finish_stretch();
            self.preserve_pitch = preserve_pitch;
        }
        // Fades follow source samples, including those delayed by WSOLA.
        let edited = self.prepare_preview(input, shared);
        self.playback_frame = self.playback_frame.saturating_add((input.len() / 2) as u64);
        let input = if edited { &self.preview_buf[..] } else { input };
        if self.preserve_pitch {
            self.wsola.process(input, &mut self.speed_buf);
        } else {
            self.resampler.process(input, &mut self.speed_buf);
        }

        self.apply_effects(out);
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

    pub fn finish(&mut self, out: &mut Vec<f32>, _shared: &DspSharedParams) {
        self.speed_buf.clear();
        self.finish_stretch();
        self.apply_effects(out);
    }

    fn prepare_preview(&mut self, input: &[f32], shared: &DspSharedParams) -> bool {
        use super::edit::{Fades, linear_gain};

        if input.is_empty() {
            return false;
        }
        let active = shared.is_edit_preview_active();
        if !active && self.preview_remaining == 0 && self.preview_target == 1.0 {
            self.preview_gain = Some(1.0);
            return false;
        }
        let (trim_start, trim_end, fade_in, fade_out, gain_db) = if active {
            shared.edit_preview_params()
        } else {
            (0.0, 0.0, 0.0, 0.0, 0.0)
        };
        let target = linear_gain(gain_db);
        if self.preview_gain.is_some() && self.preview_target != target {
            self.preview_remaining = (self.sample_rate / 200).max(1);
        }
        self.preview_target = target;
        let gain = self.preview_gain.get_or_insert(target);
        let frame = |sec: f32| (f64::from(sec) * f64::from(self.sample_rate)).round() as u64;
        let start = frame(trim_start);
        let length = frame(trim_end).saturating_sub(start);
        let selection = active && shared.selection_only();
        let fades = Fades::new(self.sample_rate, fade_in.into(), fade_out.into());
        self.preview_buf.clear();
        self.preview_buf.extend_from_slice(input);
        for (i, pair) in self
            .preview_buf
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .enumerate()
        {
            if self.preview_remaining > 0 {
                *gain += (target - *gain) / self.preview_remaining as f32;
                self.preview_remaining -= 1;
            } else if !active {
                break;
            }
            let position = self.playback_frame.saturating_add(i as u64);
            if selection && (position < start || position - start >= length) {
                pair.fill(0.0);
                continue;
            }
            let mut factor = *gain;
            if let Some(offset) = self
                .playback_frame
                .saturating_add(i as u64)
                .checked_sub(start)
            {
                factor *= fades.factor(offset, length);
            }
            pair[0] *= factor;
            pair[1] *= factor;
        }
        true
    }

    fn apply_effects(&mut self, out: &mut Vec<f32>) {
        self.eq.process_interleaved(&mut self.speed_buf);
        out.extend_from_slice(&self.speed_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_preview_silences_a_packet_crossing_the_out_point() {
        let shared = DspSharedParams::new();
        shared.set_edit_preview(true, 0.001, 0.002, 0., 0., 0.);
        shared.set_selection_only(true);
        let mut dsp = DspProcessor::new(48000);
        let mut out = vec![];
        dsp.process_packet(&[0.3; 288], &mut out, &shared);
        dsp.finish(&mut out, &shared);
        assert!(out[..96].iter().chain(&out[192..]).all(|x| *x == 0.));
        assert!(out[96..192].iter().all(|x| *x > 0.2));
    }

    #[test]
    fn export_freezes_settings_without_replaying_preview() {
        let shared = DspSharedParams::new();
        shared.apply_preset(EqPreset::Rock);
        shared.set_speed(1.5);
        shared.set_preserve_pitch(false);
        shared.set_edit_preview(true, 0.0, 3.0, 1.0, 0.0, 6.0);
        let snapshot = shared.export_snapshot();
        shared.apply_preset(EqPreset::Flat);
        shared.set_speed(1.0);
        shared.set_eq_enabled(false);
        assert!(snapshot.is_eq_enabled());
        assert_eq!(snapshot.preamp(), -1.0);
        assert_eq!(snapshot.band(0), 4.0);
        assert_eq!(snapshot.speed(), 1.5);
        assert!(!snapshot.preserve_pitch());
        assert!(!snapshot.is_edit_preview_active());
        assert!(shared.is_edit_preview_active());
    }

    #[test]
    fn eq_transition_spans_packets_and_bypass_removes_preamp() {
        let mut eq = TenBandEqualizer::new(48_000);
        eq.process_interleaved(&mut [0.1; 2]);
        eq.update_coefficients(6.0206, &[0.0; 10]);
        let mut ramp = [0.1; 480];
        for packet in ramp.chunks_mut(34) {
            eq.process_interleaved(packet);
        }
        assert!((ramp[238] - 0.15).abs() < 1e-5);
        assert!((ramp[479] - 0.2).abs() < 1e-5);
        assert!(ramp.windows(2).all(|p| (p[1] - p[0]).abs() < 0.001));
        eq.set_enabled(false);
        let mut bypass = [0.1; 500];
        eq.process_interleaved(&mut bypass);
        assert_eq!(bypass[499], 0.1);
        eq.set_enabled(true);
        eq.reset_state();
        let mut start = [0.1; 2];
        eq.process_interleaved(&mut start);
        assert!((start[0] - 0.2).abs() < 1e-5);
    }

    #[test]
    fn preview_gain_ramps_across_packets_and_returns_to_unity() {
        let shared = DspSharedParams::new();
        let mut dsp = DspProcessor::new(48_000);
        let mut out = Vec::new();
        dsp.process_packet(&[0.1; 2], &mut out, &shared);
        shared.set_edit_preview(true, 0.0, 2.0, 0.0, 0.0, 6.0206);
        for _ in 0..2 {
            dsp.process_packet(&[0.1; 240], &mut out, &shared);
        }
        assert!((out[240] - 0.15).abs() < 1e-5);
        assert!((out[480] - 0.2).abs() < 1e-5);
        shared.set_edit_preview(false, 0.0, 0.0, 0.0, 0.0, 0.0);
        dsp.process_packet(&[0.1; 480], &mut out, &shared);
        assert_eq!(out[960], 0.1);
        assert!(out.windows(2).all(|p| (p[1] - p[0]).abs() < 0.001));
    }

    #[test]
    fn invalid_samples_do_not_poison_filter_history() {
        let shared = DspSharedParams::new();
        shared.set_preamp(f32::NAN);
        shared.set_band(0, f32::INFINITY);
        shared.set_band(5, 6.0);
        shared.set_edit_preview(true, 0.0, 2.0, 0.0, 0.0, f32::NAN);
        let mut dsp = DspProcessor::new(48_000);
        let mut out = Vec::new();
        dsp.process_packet(&[f32::NAN, f32::NEG_INFINITY, 0.25, 0.0], &mut out, &shared);
        assert_eq!(&out[..2], &[0.0, 0.0]);
        assert!(out[2] > 0.25 && out[2] < 0.3);
        assert_eq!(out[3], 0.0);
    }

    #[test]
    fn bass_response_at_high_rate_and_nyquist_bypass() {
        let mut filter = BiquadFilter::new();
        filter.update_peaking(31.0, 192_000, 12.0, EQ_Q);
        let mut peak = 0.0_f32;
        for i in 0..96_000 {
            let x = 0.1 * (std::f32::consts::TAU * 31.0 * i as f32 / 192_000.0).sin();
            let y = filter.process(x);
            assert!(y.is_finite());
            if i > 80_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!((peak - 0.3981).abs() < 0.001, "peak {peak}");
        for freq in [8_000.0, 16_000.0] {
            filter.update_peaking(freq, 16_000, 12.0, EQ_Q);
            assert_eq!(filter.process(0.25), 0.25);
        }
    }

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
    fn wsola_preserves_candidate_order_and_tie_breaks() {
        for radius in [64usize, 128] {
            for target in [0, 1, 2, radius - 1, radius, radius + 1] {
                let mut reference: Vec<_> = (-(radius as isize)..=radius as isize)
                    .step_by(2)
                    .map(|delta| (target as isize + delta).max(0) as usize)
                    .collect();
                reference.dedup();
                assert!(WsolaTimeStretch::candidates(target, radius).eq(reference));
            }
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
