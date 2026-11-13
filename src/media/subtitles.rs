//! Субтитры через libass.
//!
//! Сгенерированные bindgen-биндинги libass (единый `build.rs`). Точные
//! C-сигнатуры сверять только здесь или в заголовках системы, не по памяти
//! (AGENT.md, инвариант 5).

#[allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    dead_code
)]
pub mod ffi {
    include!(concat!(env!("OUT_DIR"), "/libass_bindings.rs"));
}

pub struct Subtitles {
    _private: (),
}

impl Subtitles {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self { _private: () })
    }
}
