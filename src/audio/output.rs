//! Аудиовыход cpal + SPSC ring buffer (rtrb).
//!
//! Инвариант (AGENT.md №3): RT-колбэк cpal строго lock-free и zero-alloc —
//! только чтение из SPSC ring buffer и атомики. Никаких Mutex/RwLock,
//! аллокаций и системных вызовов в колбэке.

pub struct AudioOutput {
    _private: (),
}

impl AudioOutput {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self { _private: () })
    }

    /// Имя устройства вывода по умолчанию (для лога при старте).
    pub fn default_device_name() -> Option<String> {
        use cpal::traits::HostTrait;
        let host = cpal::default_host();
        host.default_output_device().map(|device| device.to_string())
    }
}
