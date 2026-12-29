//! Аудио-подсистема: выход cpal + SPSC ring buffer, аудио-часы.

pub mod clock;
pub mod dsp;
pub mod edit;
pub mod export;
pub mod output;
mod pcm;
pub mod tags;
pub mod tracklist;
pub mod visualizer;
pub mod waveform;
