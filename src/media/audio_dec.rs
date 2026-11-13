//! Декодер аудио на symphonia (flac, mp3, ogg, vorbis, wav, aac, alac, isomp4).
//! Аудио из FFmpeg не декодируется, пока symphonia поддерживает формат
//! (AGENT.md, инвариант 2). Пока — заглушка.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum AudioDecodeError {
    #[error("неподдерживаемый формат: {0}")]
    UnsupportedFormat(String),
}

pub struct AudioDecoder {
    path: PathBuf,
}

impl AudioDecoder {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}
