//! Метки старта от входа в `main()`. Потоки работают параллельно, поэтому
//! длительность операции измеряется между её собственными началом и концом.
//! Первая сводка печатается в `AfterRendering` UI. Медиа может появиться
//! позже, его метка пишется отдельно. Загрузку процесса и появление пикселей
//! измеряет внешний сценарий.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct Mark {
    elapsed: Duration,
    thread: ThreadId,
    name: &'static str,
}

/// Условный ноль старта (первая строка `main()`).
static START: OnceLock<Instant> = OnceLock::new();
static MARKS: Mutex<Vec<Mark>> = Mutex::new(Vec::new());
/// Сводка печатается один раз.
static SUMMARY_DONE: AtomicBool = AtomicBool::new(false);

/// Зафиксировать условный ноль старта. Вызывается первой строкой `main()`.
pub fn init() {
    let _ = START.set(Instant::now());
}

/// Мс от условного нуля (0 — профайлер не инициализирован).
// Static phase labels only. No raw tracing messages or arguments.
pub(crate) fn recent_marks() -> Vec<(u128, &'static str)> {
    let Ok(marks) = MARKS.lock() else {
        return Vec::new();
    };
    marks[marks.len().saturating_sub(8)..]
        .iter()
        .map(|m| (m.elapsed.as_millis(), m.name))
        .collect()
}

pub fn elapsed_ms() -> u64 {
    START.get().map_or(0, |s| s.elapsed().as_millis() as u64)
}

pub fn elapsed_us() -> u64 {
    START.get().map_or(0, |s| s.elapsed().as_micros() as u64)
}

/// Именованная метка времени старта (мс от нуля). Потокобезопасно.
///
/// Повторные метки с тем же именем записываются как есть (полезно для
/// параллельных фаз), поэтому для фаз «строго один раз» используйте
/// [`mark_once`].
pub fn mark(name: &'static str) {
    record(name, false);
}

/// Метка «строго один раз»: повторные вызовы с тем же именем игнорируются.
pub fn mark_once(name: &'static str) {
    record(name, true);
}

fn record(name: &'static str, once: bool) {
    let Some(start) = START.get() else { return };
    let elapsed = start.elapsed();
    let Ok(mut marks) = MARKS.lock() else { return };
    if once && marks.iter().any(|m| m.name == name) {
        return;
    }
    let thread = thread::current().id();
    marks.push(Mark {
        elapsed,
        thread,
        name,
    });
    drop(marks);
    tracing::info!(
        target: "startup",
        elapsed_ms = elapsed.as_millis() as u64,
        phase = name,
        elapsed_us = elapsed.as_micros() as u64,
        ?thread,
        "фаза старта"
    );
}

/// Снимок меток при первом AfterRendering, без блокировки рабочих потоков
/// на время сортировки, форматирования и записи в журнал.
pub fn print_summary_once() {
    if SUMMARY_DONE.swap(true, Ordering::Relaxed)
        || !tracing::enabled!(target: "startup", tracing::Level::INFO)
    {
        return;
    }
    let Ok(marks) = MARKS.lock() else { return };
    let mut sorted = marks.clone();
    drop(marks);
    sorted.sort_by_key(|m| m.elapsed);
    let mut out = String::from("метки старта при первом AfterRendering UI (мкс от main)");
    for m in sorted {
        use std::fmt::Write;
        let _ = write!(
            out,
            "\n  {:>8} {:?} {}",
            m.elapsed.as_micros(),
            m.thread,
            m.name
        );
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
        let marks = MARKS.lock().unwrap();
        assert!(marks.iter().any(|m| m.name == "prof-тест: первая метка"));
        assert_eq!(
            marks
                .iter()
                .filter(|m| m.name == "prof-тест: единственная")
                .count(),
            1,
            "mark_once не должен дублировать метку"
        );
    }

    #[test]
    fn concurrent_workers_share_once_marks_but_keep_parallel_events() {
        init();
        const WORKERS: usize = 8;
        let start = std::sync::Barrier::new(WORKERS);
        thread::scope(|scope| {
            for _ in 0..WORKERS {
                scope.spawn(|| {
                    start.wait();
                    mark_once("prof-test: shared");
                    mark("prof-test: parallel");
                });
            }
        });
        let marks = MARKS.lock().unwrap();
        let count = |name| marks.iter().filter(|m| m.name == name).count();
        assert_eq!(count("prof-test: shared"), 1);
        assert_eq!(count("prof-test: parallel"), WORKERS);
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
