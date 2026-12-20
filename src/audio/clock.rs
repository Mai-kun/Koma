//! Аудио-часы: позиция воспроизведения в микросекундах.
//!
//! Потокобезопасны без блокировок: инкрементируются только из RT-колбэка
//! `cpal` (инвариант AGENT.md №3), читаются из UI-потока. Хранят сырую
//! позицию (число поданных в устройство кадров), оценочную задержку буфера
//! (latency offset) и флаг паузы.
//!
//! Инвариант монотонности: `position_us()` не откатывается назад между
//! вызовами `set_position_us` (seek/старт). Оценка латентности буфера в RT
//! может дрожать (недогруз кольца -> латентность падает до 0, повторное
//! наполнение -> растёт) — без монотонности «слышимая» позиция в такие
//! моменты откатывалась бы на сотни миллисекунд, и видео-синхронизация
//! (audio-master) замирала/дёргалась бы вместе с часами.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

#[derive(Debug)]
pub struct AudioClock {
    /// Сырая позиция трека: сумма поданных в устройство кадров, мкс.
    /// RT-колбэк — единственный писатель (fetch_add/store, Relaxed).
    position_us: AtomicU64,
    /// Оценочная задержка буфера: объём PCM, уже поданного в кольцо, но ещё
    /// не воспроизведённого, мкс. Обновляется RT-колбэком каждый вызов.
    latency_us: AtomicU64,
    /// Последнее отданное «слышимое» значение (max-дисциплина): гарантирует
    /// монотонность `position_us()` между seek. Пишется любым читателем
    /// (CAS-free, конфликтующие записи безвредны — обе хранят максимум).
    displayed_us: AtomicU64,
    /// Пауза: RT-колбэк выводит тишину и не продвигает часы.
    paused: AtomicBool,
    /// Множитель скорости воспроизведения (0.5x .. 2.0x), f32::to_bits().
    /// Управляет ходом часов пропорционально скорости (1.5x -> 1с реального времени = +1.5с).
    speed: AtomicU32,
}

impl Default for AudioClock {
    fn default() -> Self {
        Self {
            position_us: AtomicU64::new(0),
            latency_us: AtomicU64::new(0),
            displayed_us: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            speed: AtomicU32::new(1.0_f32.to_bits()),
        }
    }
}

impl AudioClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Слышимая позиция трека, мкс: сырая позиция минус оценочная задержка
    /// буфера, строго монотонная между вызовами [`Self::set_position_us`]
    /// (регресс латентности не откатывает часы назад — позиция держится).
    pub fn position_us(&self) -> u64 {
        let cur = self
            .position_us
            .load(Ordering::Relaxed)
            .saturating_sub(self.latency_us.load(Ordering::Relaxed));
        let prev = self.displayed_us.load(Ordering::Relaxed);
        if cur > prev {
            self.displayed_us.store(cur, Ordering::Relaxed);
            cur
        } else {
            prev
        }
    }

    /// Установить позицию (seek / старт трека): сбрасывает и монотонный
    /// максимум — новая позиция ниже прежней отдаётся сразу. RT-безопасно.
    pub fn set_position_us(&self, us: u64) {
        self.position_us.store(us, Ordering::Relaxed);
        // Максимум сбрасывается на «слышимую» позицию (с текущей латент-
        // ностью), а не на сырую — иначе до первого движения часов position_us
        // вернула бы сырую позицию, игнорируя латентность буфера.
        let audible = us.saturating_sub(self.latency_us.load(Ordering::Relaxed));
        self.displayed_us.store(audible, Ordering::Relaxed);
    }

    /// Оценочная задержка буфера, мкс (для UI-диагностики/логов).
    #[allow(dead_code)]
    pub fn latency_us(&self) -> u64 {
        self.latency_us.load(Ordering::Relaxed)
    }

    /// RT-колбэк: сообщить оценочную задержку буфера, мкс.
    ///
    /// ВАЖНО: сюда идёт только задержка, ещё НЕ учтённая в `position_us`
    /// (например, внутренняя буферизация устройства). Остаток кольца
    /// подавать нельзя: сырая позиция считает сэмплы, ВЫЧИТАННЫЕ из кольца,
    /// поэтому вычитание его заполнения дважды учитывает одни и те же
    /// сэмплы — при наполнении кольца позиция откатывалась бы назад.
    pub fn set_latency_us(&self, us: u64) {
        self.latency_us.store(us, Ordering::Relaxed);
    }

    /// RT-колбэк: учесть `frames` фактически поданных кадров на частоте
    /// `sample_rate` с учётом текущей скорости воспроизведения (lock-free, без аллокаций).
    pub fn add_samples_played(&self, frames: u64, sample_rate: u32) {
        if sample_rate == 0 || frames == 0 {
            return;
        }
        let speed = self.speed();
        let us =
            ((frames as f64 * 1_000_000.0 * speed as f64) / f64::from(sample_rate)).round() as u64;
        self.position_us.fetch_add(us, Ordering::Relaxed);
    }

    /// Установить множитель скорости воспроизведения (0.25x .. 4.0x).
    pub fn set_speed(&self, speed: f32) {
        let clamped = speed.clamp(0.25, 4.0);
        self.speed.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Текущий множитель скорости воспроизведения.
    pub fn speed(&self) -> f32 {
        let bits = self.speed.load(Ordering::Relaxed);
        if bits == 0 { 1.0 } else { f32::from_bits(bits) }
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
        // Старт: латентность известна ДО установки позиции (реальный порядок
        // при seek: кольцо осушено, латентность ~0; здесь — 4 мс).
        clock.set_latency_us(4_000);
        clock.set_position_us(10_000);
        assert_eq!(clock.position_us(), 6_000);
        // Дрожание латентности вверх НЕ откатывает часы назад: позиция
        // держится на последнем монотонном значении (между seek).
        clock.set_latency_us(20_000);
        assert_eq!(clock.position_us(), 6_000, "часы не отматываются назад");
        clock.set_position_us(60_000);
        assert_eq!(clock.position_us(), 40_000, "seek сбрасывает монотонность");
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

    /// Сценарий недогруза кольца (холодный старт): кольцо опустело — сырая
    /// позиция замирает (тишина), продюсер заново наполнил кольцо —
    /// позиция не должна откатываться назад ни в какой момент.
    #[test]
    fn underrun_refill_does_not_rewind() {
        let clock = AudioClock::new();
        clock.set_position_us(10_000_000);
        assert_eq!(clock.position_us(), 10_000_000);
        // Недогруз: тишина (сырая позиция не растёт), продюсер наполняет
        // кольцо — латентность скачет, часы не откатываются.
        for iter in 0..100u64 {
            clock.set_latency_us(if iter % 2 == 0 { 500_000 } else { 0 });
            assert_eq!(
                clock.position_us(),
                10_000_000,
                "недогруз/наполнение кольца не откатывает часы"
            );
        }
        // Воспроизведение возобновилось — часы идут вперёд.
        for _ in 0..100 {
            clock.add_samples_played(48, 48_000); // +1 мс за итерацию
        }
        assert!(
            clock.position_us() > 10_000_000,
            "часы идут вперёд после недогруза"
        );
    }

    #[test]
    fn paused_flag() {
        let clock = AudioClock::new();
        assert!(!clock.is_paused());
        clock.set_paused(true);
        assert!(clock.is_paused());
    }

    /// Конкурентность: RT-колбэк (писатель) против UI-потока (читатель).
    /// Часы строго монотонны между set_position_us в обеих фазах: фаза 1 —
    /// стабильная латентность, фаза 2 — дрожание латентности 0..5000 мкс
    /// (недогрузы/наполнения кольца) — max-дисциплина гасит регрессии.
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
            assert!(
                now >= last,
                "фаза 1 (стабильная латентность): {last} -> {now}"
            );
            last = now;
        }

        // Фаза 2: дрожание латентности — монотонность сохраняется.
        jitter_on.store(true, Ordering::Relaxed);
        for _ in 0..10_000 {
            let now = clock.position_us();
            assert!(
                now >= last,
                "фаза 2 (дрожание латентности): {last} -> {now}"
            );
            last = now;
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    /// Seek: set_position_us перезаписывает накопленную позицию (часы не
    /// суммируют старое с новым) и сбрасывает монотонный максимум —
    /// перемотка назад уменьшает позицию сразу.
    #[test]
    fn seek_overwrites_position() {
        let clock = AudioClock::new();
        clock.add_samples_played(480, 48_000); // 10 мс
        assert_eq!(clock.position_us(), 10_000);
        clock.set_position_us(60_000_000);
        clock.add_samples_played(48, 48_000);
        assert_eq!(
            clock.position_us(),
            60_001_000,
            "позиция после seek = новая + 1 мс"
        );
        // Перемотка назад: монотонный максимум сброшен новой позицией.
        clock.set_position_us(5_000_000);
        assert_eq!(clock.position_us(), 5_000_000);
    }

    /// Проверка пропорционального движения AudioClock при скорости 0.5x, 1.5x, 2.0x
    /// и отсутствия скачков при смене скорости на лету.
    #[test]
    fn speed_proportional_and_dynamic_change() {
        let clock = AudioClock::new();
        assert_eq!(clock.speed(), 1.0);

        // 1.0x: 48 000 кадров на 48 кГц = 1.0 секунда трека (1 000 000 мкс)
        clock.add_samples_played(48_000, 48_000);
        assert_eq!(clock.position_us(), 1_000_000);

        // Переключение на 1.5x: позиция не прыгает
        clock.set_speed(1.5);
        assert_eq!(clock.speed(), 1.5);
        assert_eq!(clock.position_us(), 1_000_000);

        // Следующая 1.0 секунда реального времени (48 000 кадров) продвигает трек на +1.5с
        clock.add_samples_played(48_000, 48_000);
        assert_eq!(clock.position_us(), 2_500_000);

        // Переключение на 0.5x: позиция не прыгает
        clock.set_speed(0.5);
        assert_eq!(clock.position_us(), 2_500_000);

        // Следующая 1.0 секунда реального времени продвигает трек на +0.5с
        clock.add_samples_played(48_000, 48_000);
        assert_eq!(clock.position_us(), 3_000_000);
    }
}
