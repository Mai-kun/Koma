//! Живой анализатор спектра аудио (FFT / 32 полосы частот).
//!
//! Инварианты:
//! 1. RT-колбэк cpal передаёт сэмплы через lock-free кольцо без аллокаций и мьютексов.
//! 2. Энергосбережение: при паузе полосы плавно опускаются в 0, после чего таймер
//!    визуализатора полностью останавливается (0% CPU на паузе!).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub const SPECTRUM_BANDS: usize = 32;
pub const FFT_SIZE: usize = 512;

/// Создать канал визуализатора:
/// - `enabled`: флаг активности визуализатора (атомик для RT-колбэка)
/// - `producer`: конец для RT-колбэка cpal (zero-alloc и lock-free)
/// - `consumer`: конец для UI-потока (процессора FFT)
pub fn create_visualizer_channel() -> (Arc<AtomicBool>, rtrb::Producer<f32>, rtrb::Consumer<f32>) {
    let enabled = Arc::new(AtomicBool::new(false));
    let (producer, consumer) = rtrb::RingBuffer::new(4096);
    (enabled, producer, consumer)
}

/// Процессор спектрального анализа (живет в UI потоке / таймере Slint).
pub struct VisualizerProcessor {
    consumer: rtrb::Consumer<f32>,
    /// Кольцевой буфер сэмплов для FFT (512 сэмплов)
    buf: [f32; FFT_SIZE],
    buf_idx: usize,
    /// Окно Хэннинга
    window: [f32; FFT_SIZE],
    /// Текущие уровни полос (0.0 .. 1.0) с плавным затуханием
    levels: [f32; SPECTRUM_BANDS],
    /// Таблица границ частотных полос (индексы bin FFT)
    band_bins: [(usize, usize); SPECTRUM_BANDS],
}

impl VisualizerProcessor {
    pub fn new(consumer: rtrb::Consumer<f32>, sample_rate: u32) -> Self {
        let mut window = [0.0_f32; FFT_SIZE];
        for (i, w) in window.iter_mut().enumerate() {
            // Окно Ханна: 0.5 * (1 - cos(2*pi*n / (N-1)))
            *w = 0.5
                * (1.0 - (2.0 * std::f32::consts::PI * (i as f32) / (FFT_SIZE as f32 - 1.0)).cos());
        }

        // Reserve one FFT bin per band before distributing the rest
        // logarithmically. A 512-point FFT cannot resolve 35 Hz at 48 kHz.
        let bin_hz = sample_rate.max(1) as f32 / FFT_SIZE as f32;
        let mut start = (35.0 / bin_hz)
            .ceil()
            .clamp(1., (FFT_SIZE / 2 - SPECTRUM_BANDS) as f32) as usize;
        let end = ((16000.0 / bin_hz).ceil() as usize).clamp(start + SPECTRUM_BANDS, FFT_SIZE / 2);
        let first = start;
        let extra = end - first - SPECTRUM_BANDS;
        let mut band_bins = [(0, 0); SPECTRUM_BANDS];
        for (b, bin) in band_bins.iter_mut().enumerate() {
            let fraction = (b + 1) as f32 / SPECTRUM_BANDS as f32;
            let next = first + b + ((extra + 1) as f32).powf(fraction).round() as usize;
            *bin = (start, next);
            start = next;
        }

        Self {
            consumer,
            buf: [0.0; FFT_SIZE],
            buf_idx: 0,
            window,
            levels: [0.0; SPECTRUM_BANDS],
            band_bins,
        }
    }

    /// Обновление спектра. Возвращает:
    /// `(still_active, levels)`
    /// - `still_active == false` означает, что звук на паузе и все полосы опустились в 0.
    ///   Таймер UI обязан остановиться для экономии батареи (0% CPU!).
    pub fn update(&mut self, is_paused: bool) -> (bool, [f32; SPECTRUM_BANDS]) {
        let mut got_new_data = false;

        // Вычитываем все доступные сэмплы из lock-free кольца
        for _ in 0..self.consumer.slots() {
            let Ok(sample) = self.consumer.pop() else {
                break;
            };
            if !is_paused {
                self.buf[self.buf_idx] = if sample.is_finite() {
                    sample.clamp(-1., 1.)
                } else {
                    0.
                };
                self.buf_idx = (self.buf_idx + 1) % FFT_SIZE;
                got_new_data = true;
            }
        }

        if !is_paused && got_new_data {
            // Подготовка окна
            let mut re = [0.0_f32; FFT_SIZE];
            let mut im = [0.0_f32; FFT_SIZE];
            let start = self.buf_idx;
            for (i, r) in re.iter_mut().enumerate() {
                let sample = self.buf[(start + i) % FFT_SIZE];
                *r = sample * self.window[i];
            }

            // Вычисление FFT in-place
            radix2_fft(&mut re, &mut im);

            // Группировка в 32 полосы
            for (b, &(b_start, b_end)) in self.band_bins.iter().enumerate() {
                let mut max_mag = 0.0_f32;
                for i in b_start..b_end {
                    let mag = (re[i] * re[i] + im[i] * im[i]).sqrt();
                    if mag > max_mag {
                        max_mag = mag;
                    }
                }

                // Нормализация FFT (когерентный коэффициент усиления окна Ханна N / 4 для пика синуса 0 dBFS)
                let norm_mag = max_mag / ((FFT_SIZE - 1) as f32 * 0.25);
                // Наклон частотной шкалы (+0.25 dB на полосу) для естественного баланса высоких частот
                let tilt_db = (b as f32) * 0.25;
                let db = 20.0 * (norm_mag + 1e-6).log10() + tilt_db;

                // Диапазон ~ -55 dB .. 0 dB с мягкой компрессией (живое «дыхание» под музыку)
                let norm = ((db + 55.0) / 55.0).clamp(0.0, 1.0);
                let target = norm.powf(0.85);

                // Плавная атака (быстрее) и мягкий спад (медленнее)
                if target > self.levels[b] {
                    self.levels[b] = self.levels[b] * 0.35 + target * 0.65;
                } else {
                    self.levels[b] = (self.levels[b] * 0.82 - 0.008).max(target);
                }
            }
        } else {
            if is_paused {
                self.buf.fill(0.);
                self.buf_idx = 0;
            }
            // На паузе: полосы плавно затухают в 0
            for val in self.levels.iter_mut() {
                *val = (*val * 0.80 - 0.015).max(0.0);
            }
        }

        let still_active = self.levels.iter().any(|&v| v > 0.005);
        if !still_active {
            self.levels.fill(0.0);
        }

        (still_active, self.levels)
    }

    /// Немедленный сброс уровней в 0 (например, при выключении визуализатора).
    pub fn reset(&mut self) {
        self.levels.fill(0.0);
        self.buf.fill(0.0);
        self.buf_idx = 0;
        for _ in 0..self.consumer.slots() {
            let _ = self.consumer.pop();
        }
    }
}

/// Быстрое преобразование Фурье (Radix-2 Cooley-Tukey FFT) на 512 точек.
/// Выполняется in-place за ~15 микросекунд.
pub fn radix2_fft(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE]) {
    // 1. Bit-reversal перестановка
    let mut j = 0;
    for i in 0..FFT_SIZE - 1 {
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
        let mut k = FFT_SIZE >> 1;
        while k <= j {
            j -= k;
            k >>= 1;
        }
        j += k;
    }

    // 2. Бабочки Cooley-Tukey
    let mut len = 2;
    while len <= FFT_SIZE {
        let half = len >> 1;
        let angle = -2.0 * std::f32::consts::PI / (len as f32);
        let w_step_re = angle.cos();
        let w_step_im = angle.sin();

        let mut i = 0;
        while i < FFT_SIZE {
            let mut w_re = 1.0_f32;
            let mut w_im = 0.0_f32;

            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];

                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;

                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;

                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;

                let next_w_re = w_re * w_step_re - w_im * w_step_im;
                let next_w_im = w_re * w_step_im + w_im * w_step_re;
                w_re = next_w_re;
                w_im = next_w_im;
            }
            i += len;
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_are_disjoint_and_pause_clears_the_analysis_window() {
        for rate in [8000, 44100, 48000, 96000, 192000] {
            let (_, mut producer, consumer) = create_visualizer_channel();
            let mut viz = VisualizerProcessor::new(consumer, rate);
            assert!(viz.band_bins.windows(2).all(|pair| pair[0].1 == pair[1].0));
            assert!(
                viz.band_bins
                    .iter()
                    .all(|&(lo, hi)| lo > 0 && lo < hi && hi <= FFT_SIZE / 2)
            );
            for value in [1., f32::NAN, f32::INFINITY] {
                producer.push(value).unwrap();
            }
            viz.update(false);
            assert!(viz.buf.iter().all(|s| s.is_finite()));
            viz.update(true);
            assert_eq!(viz.buf, [0.; FFT_SIZE]);
        }
    }

    #[test]
    fn test_fft_impulse_flat_spectrum() {
        let mut re = [0.0_f32; FFT_SIZE];
        let mut im = [0.0_f32; FFT_SIZE];
        re[0] = 1.0; // Дельта-импульс

        radix2_fft(&mut re, &mut im);

        // Спектр дельта-импульса постоянен по всем частотам
        for i in 0..FFT_SIZE {
            let mag = (re[i] * re[i] + im[i] * im[i]).sqrt();
            assert!((mag - 1.0).abs() < 1e-4);
        }
    }

    #[test]
    fn test_fft_sine_peak() {
        let mut re = [0.0_f32; FFT_SIZE];
        let mut im = [0.0_f32; FFT_SIZE];

        // 8 периодов на 512 сэмплов -> пик на bin 8
        for (i, val) in re.iter_mut().enumerate() {
            *val = (2.0 * std::f32::consts::PI * 8.0 * (i as f32) / (FFT_SIZE as f32)).sin();
        }

        radix2_fft(&mut re, &mut im);

        let mut peak_bin = 0;
        let mut peak_mag = 0.0_f32;
        for i in 0..FFT_SIZE / 2 {
            let mag = (re[i] * re[i] + im[i] * im[i]).sqrt();
            if mag > peak_mag {
                peak_mag = mag;
                peak_bin = i;
            }
        }
        assert_eq!(peak_bin, 8);
    }

    #[test]
    fn test_visualizer_decay_to_zero_on_pause() {
        let (_, consumer) = rtrb::RingBuffer::new(1024);
        let mut viz = VisualizerProcessor::new(consumer, 48000);
        // Задаём искусственные ненулевые уровни
        viz.levels.fill(0.8);

        let mut active = true;
        for _ in 0..40 {
            let (is_active, _) = viz.update(true); // на паузе
            active = is_active;
            if !active {
                break;
            }
        }
        assert!(!active, "полосы должны полностью затухнуть в 0 на паузе");
        for &l in &viz.levels {
            assert_eq!(l, 0.0);
        }
    }

    #[test]
    fn test_visualizer_normalization_sine_0db() {
        let (producer, consumer) = rtrb::RingBuffer::new(1024);
        let mut viz = VisualizerProcessor::new(consumer, 48000);
        let mut prod = producer;

        // Подаём синусоиду 0 dBFS (амплитуда 1.0) на частоте 1 кГц
        let sample_rate = 48000.0_f32;
        let freq = 1000.0_f32;
        for i in 0..FFT_SIZE {
            let s = (2.0 * std::f32::consts::PI * freq * (i as f32) / sample_rate).sin();
            let _ = prod.push(s);
        }

        // 1-й кадр (начало атаки)
        let (still_active, _) = viz.update(false);
        assert!(still_active);

        // 2-й и 3-й кадры с теми же сэмплами для выхода на пиковый уровень атаки
        for i in 0..FFT_SIZE {
            let s = (2.0 * std::f32::consts::PI * freq * (i as f32) / sample_rate).sin();
            let _ = prod.push(s);
        }
        let (_, levels) = viz.update(false);

        let max_level = levels.iter().copied().fold(0.0_f32, f32::max);
        // При 0 dBFS пиковый уровень должен быть живым и в пределах 0.8..1.0, не упираясь всеми полосами в потолок
        assert!((0.8..=1.0).contains(&max_level), "max_level: {}", max_level);
        // Не все полосы должны быть 1.0 (не сплошная стена)
        let count_ceiling = levels.iter().filter(|&&v| v > 0.99).count();
        assert!(
            count_ceiling <= 2,
            "полосы не должны упираться стеной в потолок"
        );
    }
}
