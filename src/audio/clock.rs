//! Аудио-часы: позиция воспроизведения в микросекундах.
//!
//! Потокобезопасны без блокировок: инкрементируются только из RT-колбэка
//! `cpal` (инвариант AGENT.md №3), читаются из UI-потока. Хранят сырую
//! позицию (число поданных в устройство кадров), оценочную задержку буфера
//! (latency offset) и флаг паузы.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[derive(Debug, Default)]
pub struct AudioClock {
    /// Сырая позиция трека: сумма поданных в устройство кадров, мкс.
    /// RT-колбэк — единственный писатель (fetch_add/store, Relaxed).
    position_us: AtomicU64,
    /// Оценочная задержка буфера: объём PCM, уже поданного в кольцо, но ещё
    /// не воспроизведённого, мкс. Обновляется RT-колбэком каждый вызов.
    latency_us: AtomicU64,
    /// Пауза: RT-колбэк выводит тишину и не продвигает часы.
    paused: AtomicBool,
}

impl AudioClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Слышимая позиция трека, мкс: сырая позиция минус оценочная задержка
    /// буфера (кадры уже ушли в кольцо/устройство, но ещё не звучали).
    pub fn position_us(&self) -> u64 {
        self.position_us
            .load(Ordering::Relaxed)
            .saturating_sub(self.latency_us.load(Ordering::Relaxed))
    }

    /// Установить позицию (seek / старт трека). RT-безопасно.
    pub fn set_position_us(&self, us: u64) {
        self.position_us.store(us, Ordering::Relaxed);
    }

    /// Оценочная задержка буфера, мкс (для UI-диагностики/логов).
    #[allow(dead_code)]
    pub fn latency_us(&self) -> u64 {
        self.latency_us.load(Ordering::Relaxed)
    }

    /// RT-колбэк: сообщить оценочную задержку буфера, мкс.
    pub fn set_latency_us(&self, us: u64) {
        self.latency_us.store(us, Ordering::Relaxed);
    }

    /// RT-колбэк: учесть `frames` фактически поданных кадров на частоте
    /// `sample_rate` (lock-free, без аллокаций).
    pub fn add_samples_played(&self, frames: u64, sample_rate: u32) {
        if sample_rate == 0 || frames == 0 {
            return;
        }
        let us = frames.saturating_mul(1_000_000) / u64::from(sample_rate);
        self.position_us.fetch_add(us, Ordering::Relaxed);
    }

    /// Пауза: RT-колбэк выводит тишину и не продвигает часы.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn position_accounts_latency() {
        let clock = AudioClock::new();
        clock.set_position_us(10_000);
        clock.set_latency_us(4_000);
        assert_eq!(clock.position_us(), 6_000);
        clock.set_latency_us(20_000);
        // Латентность больше позиции — не уходим в отрицательные.
        assert_eq!(clock.position_us(), 0);
    }

    #[test]
    fn add_samples_played_converts_to_us() {
        let clock = AudioClock::new();
        // 48 кадров на 48 кГц == 1000 мкс.
        clock.add_samples_played(48, 48_000);
        assert_eq!(clock.position_us(), 1_000);
        clock.add_samples_played(48, 48_000);
        assert_eq!(clock.position_us(), 2_000);
        // Нулевые аргументы не двигают часы.
        clock.add_samples_played(0, 48_000);
        clock.add_samples_played(48, 0);
        assert_eq!(clock.position_us(), 2_000);
    }

    #[test]
    fn paused_flag() {
        let clock = AudioClock::new();
        assert!(!clock.is_paused());
        clock.set_paused(true);
        assert!(clock.is_paused());
    }

    /// Конкурентность: RT-колбэк (писатель) против UI-потока (читатель).
    /// Фаза 1 (стабильная латентность): позиция строго монотонна. Фаза 2
    /// (дрожание оценки латентности): «слышимая» позиция может проседать
    /// только в пределах дрожания — `saturating_sub` гарантирует неотрицательность.
    /// Фазы переключает ЧИТАТЕЛЬ общим флагом — счётчики сторон не связаны
    /// (иначе быстрый писатель начинал дрожать во время фазы 1 читателя).
    #[test]
    fn concurrent_writer_reader_monotonic() {
        let clock = Arc::new(AudioClock::new());
        clock.set_position_us(500_000); // стартовая позиция > задержки

        let stop = Arc::new(AtomicBool::new(false));
        let jitter_on = Arc::new(AtomicBool::new(false));
        let writer = {
            let clock = Arc::clone(&clock);
            let stop = Arc::clone(&stop);
            let jitter_on = Arc::clone(&jitter_on);
            std::thread::spawn(move || {
                // Имитация RT-колбэка: 48 кадров на 48 кГц каждую итерацию.
                let mut iter = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    clock.add_samples_played(48, 48_000);
                    if jitter_on.load(Ordering::Relaxed) {
                        // Фаза 2: дрожание латентности 0..5000 мкс.
                        clock.set_latency_us((iter * 7) % 5000);
                    }
                    iter += 1;
                }
            })
        };

        let mut last = clock.position_us();
        for _ in 0..10_000 {
            let now = clock.position_us();
            assert!(now >= last, "фаза 1 (стабильная латентность): {last} -> {now}");
            last = now;
        }

        // Фаза 2: включаем дрожание латентности и ослабляем инвариант.
        jitter_on.store(true, Ordering::Relaxed);
        for _ in 0..10_000 {
            let now = clock.position_us();
            // Проседание не больше максимального дрожания латентности.
            assert!(
                now + 5_000 >= last,
                "фаза 2: проседание больше дрожания латентности: {last} -> {now}"
            );
            last = now;
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    /// Seek: set_position_us перезаписывает накопленную позицию (часы не
    /// суммируют старое с новым).
    #[test]
    fn seek_overwrites_position() {
        let clock = AudioClock::new();
        clock.add_samples_played(480, 48_000); // 10 мс
        assert_eq!(clock.position_us(), 10_000);
        clock.set_position_us(60_000_000);
        clock.add_samples_played(48, 48_000);
        assert_eq!(clock.position_us(), 60_001_000, "позиция после seek = новая + 1 мс");
    }
}
