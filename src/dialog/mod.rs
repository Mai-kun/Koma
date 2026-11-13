//! Диалоги открытия файлов: кроссплатформенный фасад.
//!
//! Платформенные `#[cfg]` локализованы в бэкенд-файлах (по образцу
//! `src/media/hwaccel.rs`); общий код и сигнатура фасада платформенно-нейтральны:
//!
//! - **Linux**: ленивый GTK3 через dlopen ([`gtk`]) — `libgtk-3.so.0` НЕ
//!   попадает в DT_NEEDED бинарника, загрузка GTK-стека (~30–37 мс, замер
//!   dlopen RTLD_LAZY) уходит со старта к моменту первого диалога;
//! - **прочие платформы** (Windows/macOS): `rfd` — IFileDialog / NSOpenPanel.

#[cfg(target_os = "linux")]
mod gtk;
#[cfg(target_os = "linux")]
pub use gtk::{pick_file, pick_files};

#[cfg(not(target_os = "linux"))]
mod rfd_backend;
#[cfg(not(target_os = "linux"))]
pub use rfd_backend::{pick_file, pick_files};
