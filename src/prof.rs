//! Легковесное профилирование холодного старта: от входа в `main()` до
//! завершения первого кадра рендера (первый `BeforeRendering` +
//! `AfterRendering`).
//!
//! Принцип работы:
//! - [`init`] вызывается первой строкой `main()` — фиксирует условный ноль;
//! - [`mark`] / [`mark_once`] ставят именованные метки (мс от нуля) из любого
//!   потока: окно Slint, `pl_opengl_create`, декодирование zune-image, cpal +
//!   symphonia, ленивая инициализация FFmpeg, скан плейлиста;
//! - [`print_summary_once`] печатает breakdown по фазам один раз — после
//!   первого завершённого кадра (`AfterRendering`). Метки, пришедшие позже
//!   (обложки, поздние декоды), остаются обычными строками лога.
//!
//! Накладные расходы: одна мьютексная вставка на метку; в горячих путях
//! рендера профайлер не вызывается. Целевые метрики старта: 15–25 мс для
//! фото/аудио, 35–50 мс для видео.

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Условный ноль старта (первая строка `main()`).
static START: OnceLock<Instant> = OnceLock::new();
/// Метки: (мс от нуля, имя фазы).
static MARKS: OnceLock<Mutex<Vec<(u64, String)>>> = OnceLock::new();
/// Сводка печатается один раз.
static SUMMARY_DONE: AtomicBool = AtomicBool::new(false);

/// Зафиксировать условный ноль старта. Вызывается первой строкой `main()`.
pub fn init() {
    let _ = START.set(Instant::now());
    let _ = MARKS.set(Mutex::new(Vec::new()));
}

/// Мс от условного нуля (0 — профайлер не инициализирован).
pub fn elapsed_ms() -> u64 {
    START.get().map_or(0, |s| s.elapsed().as_millis() as u64)
}

/// Именованная метка времени старта (мс от нуля). Потокобезопасно.
///
/// Повторные метки с тем же именем записываются как есть (полезно для
/// параллельных фаз), поэтому для фаз «строго один раз» используйте
/// [`mark_once`].
pub fn mark(name: &str) {
    let Some(marks) = MARKS.get() else { return };
    let ms = elapsed_ms();
    if let Ok(mut v) = marks.lock() {
        v.push((ms, name.to_string()));
    }
    tracing::info!(target: "startup", elapsed_ms = ms, phase = name, "фаза старта");
}

/// Метка «строго один раз»: повторные вызовы с тем же именем игнорируются.
pub fn mark_once(name: &str) {
    let Some(marks) = MARKS.get() else { return };
    if let Ok(v) = marks.lock()
        && v.iter().any(|(_, n)| n == name)
    {
        return;
    }
    mark(name);
}

/// Breakdown по фазам (печатается один раз — после первого завершённого
/// кадра). Метки сортируются по времени; дельта — время, проведённое в фазе
/// между соседними метками.
pub fn print_summary_once() {
    if SUMMARY_DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some(marks) = MARKS.get() else { return };
    let Ok(v) = marks.lock() else { return };

    let mut sorted: Vec<(u64, &str)> = v.iter().map(|(ms, n)| (*ms, n.as_str())).collect();
    sorted.sort_by_key(|(ms, _)| *ms);

    let mut out = String::from("профиль холодного старта (breakdown по фазам):\n");
    let mut prev = 0u64;
    for (ms, name) in &sorted {
        out.push_str(&format!("  {ms:>5} мс (+{:<3}) {name}\n", ms - prev));
        prev = *ms;
    }
    if let Some(&(total, _)) = sorted.last() {
        let budget = if total > 50 {
            "ПРЕВЫШЕНА"
        } else {
            "в норме"
        };
        out.push_str(&format!(
            "  итого до первого кадра: {total} мс (цели: 15–25 мс фото/аудио, 35–50 мс видео — {budget})"
        ));
    } else {
        out.push_str("  меток нет");
    }
    tracing::info!(target: "startup", "{out}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Тесты могут идти в произвольном порядке и в разных тестах — init
    /// идемпотентен, повторный init ноль не сбрасывает.
    #[test]
    fn init_is_idempotent_and_marks_accumulate() {
        init();
        init();
        mark("prof-тест: первая метка");
        mark_once("prof-тест: единственная");
        mark_once("prof-тест: единственная");
        let marks = MARKS.get().unwrap().lock().unwrap();
        assert!(marks.iter().any(|(_, n)| n == "prof-тест: первая метка"));
        assert_eq!(
            marks
                .iter()
                .filter(|(_, n)| n == "prof-тест: единственная")
                .count(),
            1,
            "mark_once не должен дублировать метку"
        );
    }

    #[test]
    fn elapsed_monotonic() {
        init();
        let a = elapsed_ms();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = elapsed_ms();
        assert!(b >= a);
    }
}
