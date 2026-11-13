//! Видео-пасс: загрузка кадров FFmpeg в `pl_tex` и рендер через `pl_renderer`.
//!
//! Пока — заглушка. Сигнатуры libplacebo сверять со сгенерированными
//! биндингами `src::render::placebo` / `target/.../out/placebo_bindings.rs`,
//! не по памяти (AGENT.md, инвариант 5).

use crate::render::placebo;

pub struct VideoPass {
    // TODO: pl_log -> pl_opengl -> pl_swapchain -> pl_renderer (RAII, порядок
    // уничтожения: pl_tex -> pl_renderer -> pl_opengl -> pl_log).
    _private: (),
}

impl VideoPass {
    pub fn new() -> anyhow::Result<Self> {
        // Проверка, что биндинги libplacebo слинкованы; сигнатура — из
        // сгенерированных биндингов, не по памяти (AGENT.md, инвариант 5).
        let version = unsafe { std::ffi::CStr::from_ptr(placebo::pl_version()) };
        tracing::debug!(version = version.to_string_lossy().as_ref(), "libplacebo");
        Ok(Self { _private: () })
    }

    /// Рендер текущего кадра. Возвращает `true`, если кадр был отрисован.
    pub fn render_frame(&mut self) -> anyhow::Result<bool> {
        // TODO: pl_upload + pl_render_image_swapchain внутри GlStateGuard.
        Ok(false)
    }
}
