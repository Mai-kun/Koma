//! Аппаратное ускорение декодирования.
//!
//! Единственный модуль, где разрешены платформенные
//! `#[cfg(target_os = ...)]` для логики декодирования (AGENT.md, инвариант 4).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwaccelBackend {
    /// Video Acceleration API (Linux).
    VaApi,
    /// Direct3D 11 Video Acceleration (Windows).
    D3d11Va,
    /// Программное декодирование.
    None,
}

pub fn detect_backend() -> HwaccelBackend {
    #[cfg(target_os = "linux")]
    {
        HwaccelBackend::VaApi
    }
    #[cfg(target_os = "windows")]
    {
        HwaccelBackend::D3d11Va
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        HwaccelBackend::None
    }
}
