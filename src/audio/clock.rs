//! Аудио-часы: счётчик проигранных сэмплов, инкрементируемый из RT-колбэка.

use std::sync::atomic::{AtomicU64, Ordering};

pub struct AudioClock {
    samples_played: AtomicU64,
    sample_rate: u32,
}

impl AudioClock {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            samples_played: AtomicU64::new(0),
            sample_rate,
        }
    }

    /// Только для RT-колбэка cpal: lock-free, без аллокаций.
    pub fn advance(&self, frames: u64) {
        self.samples_played.fetch_add(frames, Ordering::Relaxed);
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.samples_played.load(Ordering::Relaxed) as f64 / f64::from(self.sample_rate)
    }
}
