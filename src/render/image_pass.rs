//! Пасс изображений: декодированные `zune-image` кадры загружаются напрямую
//! в OpenGL (без инициализации FFmpeg — AGENT.md, инвариант 2).
//!
//! Пока — заглушка.

pub struct ImagePass {
    _private: (),
}

impl ImagePass {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self { _private: () })
    }

    /// Рендер текущего изображения. Возвращает `true`, если кадр был отрисован.
    pub fn render_frame(&mut self) -> anyhow::Result<bool> {
        // TODO: zune-image -> RGBA8 -> glTexImage2D внутри GlStateGuard.
        Ok(false)
    }
}
