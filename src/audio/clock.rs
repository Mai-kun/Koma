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

const COMMITTED: u64 = 1 << 63;

#[derive(Debug)]
pub struct AudioClock {
    // UI invalidates the old audio immediately. The worker requests a drain
    // only once it has stopped producing that generation of audio.
    generation: AtomicU64,
    drain_request: AtomicU64,
    drained: AtomicU64,
    ended: AtomicU64,
    // One callback-committed transition. High bit distinguishes committed
    // from pending; cancellation and commitment compete on the same CAS.
    transition: AtomicU64,
    transition_base: AtomicU64,
    previous_token: AtomicU64,
    output_terminal: AtomicU64,
    output_starved: AtomicU64,
    /// Сырая позиция трека: сумма поданных в устройство кадров, мкс.
    /// RT-колбэк либо таймер видео без звука, при перемотке сбрасывается.
    position_us: AtomicU64,
    /// Задержка устройства. Заполнение очереди декодера здесь не учитывается.
    latency_us: AtomicU64,
    /// Последнее отданное «слышимое» значение (max-дисциплина): гарантирует
    /// монотонность `position_us()` между seek. Пишется любым читателем
    /// через CAS, чтобы опоздавший читатель не перезаписал новое значение.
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
            generation: AtomicU64::new(0),
            drain_request: AtomicU64::new(0),
            drained: AtomicU64::new(0),
            ended: AtomicU64::new(u64::MAX),
            transition: AtomicU64::new(0),
            transition_base: AtomicU64::new(0),
            previous_token: AtomicU64::new(0),
            output_terminal: AtomicU64::new(u64::MAX),
            output_starved: AtomicU64::new(u64::MAX),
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
        let prev = self.displayed_us.load(Ordering::Acquire);
        let cur = self
            .position_us
            .load(Ordering::Relaxed)
            .saturating_sub(self.latency_us.load(Ordering::Relaxed));
        if cur > prev {
            match self
                .displayed_us
                .compare_exchange(prev, cur, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => cur,
                Err(updated) => updated,
            }
        } else {
            prev
        }
    }

    /// Установить позицию (seek / старт трека): сбрасывает и монотонный
    /// максимум — новая позиция ниже прежней отдаётся сразу. RT-безопасно.
    pub fn set_position_us(&self, us: u64) {
        self.position_us.store(us, Ordering::Release);
        // Максимум сбрасывается на «слышимую» позицию (с текущей латент-
        // ностью), а не на сырую — иначе до первого движения часов position_us
        // вернула бы сырую позицию, игнорируя латентность буфера.
        let audible = us.saturating_sub(self.latency_us.load(Ordering::Relaxed));
        self.displayed_us.store(audible, Ordering::Release);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Nonzero monotonic tokens belong to the controller, not path identity.
    /// The controller may arm a new token only after reconciling the old commit.
    pub fn arm_transition(&self, token: u64) -> bool {
        let generation = self.generation();
        if token == 0
            || token & COMMITTED != 0
            || self.output_starved.load(Ordering::Acquire) == generation
        {
            return false;
        }
        let state = self.transition.load(Ordering::Acquire);
        if state != 0 && state & COMMITTED == 0 {
            return false;
        }
        if state & COMMITTED != 0 {
            self.previous_token
                .store(state & !COMMITTED, Ordering::Release);
        }
        let ok = self
            .transition
            .compare_exchange(state, token, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if ok {
            // Starvation may race the arm. It owns the failure decision.
            if self.generation() != generation
                || self.output_starved.load(Ordering::Acquire) == generation
            {
                self.cancel_transition(token);
                return false;
            }
            self.clear_output_terminal(generation);
        }
        ok
    }

    pub fn is_transition_pending(&self, token: u64) -> bool {
        token != 0 && token & COMMITTED == 0 && self.transition.load(Ordering::Acquire) == token
    }

    /// False means stale or the real first-frame commit already won the race.
    pub fn cancel_transition(&self, token: u64) -> bool {
        token != 0
            && token & COMMITTED == 0
            && self
                .transition
                .compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    pub fn committed_transition(&self) -> Option<(u64, u64)> {
        let state = self.transition.load(Ordering::Acquire);
        if state & COMMITTED == 0 {
            return None;
        }
        let base = self.transition_base.load(Ordering::Acquire);
        (self.transition.load(Ordering::Acquire) == state).then_some((state & !COMMITTED, base))
    }

    pub(super) fn accepted_transition(&self, token: u64) -> bool {
        token == 0
            || self.transition.load(Ordering::Acquire) == (token | COMMITTED)
            || self.previous_token.load(Ordering::Acquire) == token
    }

    /// Callback only, after old frames' elapsed time was published and just
    /// before writing the first actual successor sample. Base precedes CAS.
    pub(super) fn commit_transition(&self, generation: u64, token: u64) -> bool {
        if self.output_starved.load(Ordering::Acquire) == generation {
            self.cancel_transition(token);
            return false;
        }
        if self.generation() != generation || !self.is_transition_pending(token) {
            return false;
        }
        self.transition_base
            .store(self.position_us.load(Ordering::Acquire), Ordering::Release);
        // All earlier samples precede this frame in the SPSC ring. Clear
        // their old token before the commit becomes observable to the UI.
        self.previous_token.store(0, Ordering::Release);
        self.transition
            .compare_exchange(
                token,
                token | COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn mark_output_terminal(&self, generation: u64) {
        if self.generation() == generation {
            self.output_terminal.store(generation, Ordering::Release);
        }
    }

    pub fn clear_output_terminal(&self, generation: u64) {
        let _ = self.output_terminal.compare_exchange(
            generation,
            u64::MAX,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Callback-only. A nonterminal underrun invalidates a gapless claim
    /// for this clock generation, including a concurrent or later arm.
    pub(super) fn mark_output_starved(&self, generation: u64) {
        if self.generation() != generation {
            return;
        }
        self.output_starved.store(generation, Ordering::Release);
        let token = self.transition.load(Ordering::Acquire);
        self.cancel_transition(token);
    }
    pub(super) fn output_terminal(&self, generation: u64) -> bool {
        self.output_terminal.load(Ordering::Acquire) == generation
    }

    pub fn invalidate(&self, pos_us: u64) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.transition.store(0, Ordering::Release);
        self.previous_token.store(0, Ordering::Release);
        self.set_latency_us(0);
        self.set_position_us(pos_us);
        generation
    }

    /// A loop is initiated by the decoder. A newer UI seek takes priority.
    pub fn begin_loop(&self, generation: u64) -> bool {
        self.generation
            .compare_exchange(
                generation,
                generation + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Called after the callback has stopped and drained the previous loop.
    pub fn finish_loop(&self, generation: u64, us: u64) {
        let pos = self.position_us.load(Ordering::Acquire);
        let displayed = self.displayed_us.load(Ordering::Acquire);
        if self.generation() == generation
            && self
                .position_us
                .compare_exchange(pos, us, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let _ = self.displayed_us.compare_exchange(
                displayed,
                us,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
    }

    pub fn request_drain(&self, generation: u64) {
        self.drain_request.store(generation, Ordering::Release);
    }

    pub fn can_drain(&self, generation: u64) -> bool {
        self.drain_request.load(Ordering::Acquire) == generation
    }

    pub fn acknowledge_drain(&self, generation: u64) {
        self.drained.store(generation, Ordering::Release);
    }

    pub fn drained(&self, generation: u64) -> bool {
        self.drained.load(Ordering::Acquire) == generation
    }

    pub fn mark_audio_ended(&self, generation: u64) {
        self.ended.store(generation, Ordering::Release);
    }

    pub fn audio_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire) == self.generation()
    }

    /// One attempt only. A concurrent seek owns the new position.
    pub fn advance_output(&self, generation: u64, delta_us: u64) -> bool {
        let pos = self.position_us.load(Ordering::Acquire);
        self.generation() == generation
            && self
                .position_us
                .compare_exchange(
                    pos,
                    pos.saturating_add(delta_us),
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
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
        let clamped = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        self.speed.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Текущий множитель скорости воспроизведения.
    pub fn speed(&self) -> f32 {
        let bits = self.speed.load(Ordering::Relaxed);
        if bits == 0 { 1.0 } else { f32::from_bits(bits) }
    }

    /// Пауза: RT-колбэк выводит тишину и не продвигает часы.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn transition_cancellation_and_commit_are_exclusive_and_old_head_survives_next_arm() {
        let clock = AudioClock::new();
        assert!(!clock.arm_transition(0));
        assert!(!clock.arm_transition(COMMITTED));
        assert!(clock.arm_transition(1));
        assert!(!clock.arm_transition(2));
        assert!(clock.cancel_transition(1));
        assert!(!clock.commit_transition(0, 1));
        assert_eq!(clock.committed_transition(), None);
        assert!(clock.arm_transition(2));
        clock.advance_output(0, 100);
        assert!(clock.commit_transition(0, 2));
        assert!(!clock.cancel_transition(2));
        assert_eq!(clock.committed_transition(), Some((2, 100)));
        assert!(clock.arm_transition(3));
        assert!(clock.accepted_transition(2));
        assert_eq!(clock.committed_transition(), None);
        clock.advance_output(0, 20);
        assert!(clock.commit_transition(0, 3));
        assert!(!clock.accepted_transition(2));
        assert!(clock.accepted_transition(3));
        assert_eq!(clock.committed_transition(), Some((3, 120)));
        let generation = clock.invalidate(50);
        assert!(!clock.commit_transition(0, 3));
        assert!(!clock.accepted_transition(3));
        clock.mark_output_terminal(generation);
        assert!(clock.output_terminal(generation));
        let next = clock.invalidate(10);
        assert!(!clock.output_terminal(next));
    }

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
