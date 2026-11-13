//! Рендер-пайплайн: libplacebo (видео/изображения) под Slint-UI (FemtoVG).
//!
//! Все вызовы libplacebo выполняются в `RenderingState::BeforeRendering` и
//! обязаны оборачиваться в `GlStateGuard` (сохранение/восстановление состояния
//! OpenGL), см. AGENT.md, инвариант 1.

pub mod image_pass;
pub mod video_pass;

/// Сгенерированные bindgen-биндинги libplacebo (единый `build.rs`).
///
/// Точные C-сигнатуры сверять только здесь или в заголовках системы,
/// не по памяти (AGENT.md, инвариант 5).
#[allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    dead_code
)]
pub mod placebo {
    include!(concat!(env!("OUT_DIR"), "/placebo_bindings.rs"));
}
