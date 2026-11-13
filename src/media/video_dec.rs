//! Декодер видео (libavcodec). Работает только в декодерных потоках:
//! UI/Render-поток никогда не читает диск и не декодирует (AGENT.md, инвариант 3).
//!
//! Пока — заглушка.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum VideoDecodeError {
    #[error("файл не найден: {0}")]
    NotFound(PathBuf),
}

pub struct VideoDecoder {
    path: PathBuf,
}

impl VideoDecoder {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn open(&self) -> Result<(), VideoDecodeError> {
        if !self.path.exists() {
            return Err(VideoDecodeError::NotFound(self.path.clone()));
        }
        // TODO: ffmpeg_lazy::runtime() + libavformat/libavcodec.
        Ok(())
    }
}
