//! Ленивая инициализация FFmpeg.
//!
//! Инвариант (AGENT.md №2): при старте приложения и при открытии изображений
//! или аудио, поддерживаемого symphonia, FFmpeg НЕ инициализируется. Вся
//! работа с `libav*` разрешена только после обращения к [`runtime`].

use std::sync::OnceLock;

pub struct FfmpegRuntime {
    pub network_init_done: bool,
}

static RUNTIME: OnceLock<FfmpegRuntime> = OnceLock::new();

/// Точка входа в FFmpeg: первый вызов инициализирует `libav*`.
pub fn runtime() -> &'static FfmpegRuntime {
    RUNTIME.get_or_init(|| {
        let code = unsafe { ffmpeg_sys_next::avformat_network_init() };
        tracing::debug!(code, "ffmpeg: avformat_network_init");
        FfmpegRuntime {
            network_init_done: code >= 0,
        }
    })
}
