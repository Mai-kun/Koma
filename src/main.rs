//! Точка входа media-player.
//!
//! Поднимает минимальное окно Slint (`background: transparent` — инвариант
//! AGENT.md №1) и логирует время старта: от первой строки `main()` до первого
//! отрисованного кадра.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

mod audio;
mod media;
mod render;
mod router;

slint::include_modules!();

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};

fn main() -> anyhow::Result<()> {
    // Условный ноль времени старта: первая строка main().
    let start = Instant::now();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let ui = MainWindow::new()?;
    tracing::info!(
        elapsed_ms = start.elapsed().as_millis() as u64,
        "окно создано (включая компиляцию загруженного UI)"
    );

    let audio_device = audio::output::AudioOutput::default_device_name();
    tracing::info!(
        device = audio_device.as_deref().unwrap_or("<нет>"),
        "аудиовыход по умолчанию"
    );

    ui.show()?;

    // Первый отрисованный кадр: RedrawRequested из winit event loop.
    let first_frame = Rc::new(Cell::new(false));
    let flag = Rc::clone(&first_frame);
    ui.window().on_winit_window_event(move |_slint_window, event| {
        if matches!(event, winit::event::WindowEvent::RedrawRequested) && !flag.get() {
            flag.set(true);
            tracing::info!(
                elapsed_ms = start.elapsed().as_millis() as u64,
                "первый кадр отрисован"
            );
        }
        EventResult::Propagate
    });

    ui.run()?;
    Ok(())
}
