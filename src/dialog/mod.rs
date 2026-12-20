//! Диалоги открытия файлов: кроссплатформенный фасад.
//!
//! Платформенные `#[cfg]` локализованы в бэкенд-файлах (по образцу
//! `src/media/hwaccel.rs`); общий код и сигнатура фасада платформенно-нейтральны:
//!
//! - **Linux**: сначала внешние `zenity` / `kdialog` ([`exec`]) — свой процесс
//!   и свой цикл событий, диалог гарантированно закрывается на Wayland рядом
//!   с крутым `winit`; если утилит нет — ленивый GTK3 через dlopen ([`gtk`]),
//!   `libgtk-3.so.0` НЕ попадает в DT_NEEDED бинарника;
//! - **прочие платформы** (Windows/macOS): `rfd` — IFileDialog / NSOpenPanel.

#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod gtk;

#[cfg(target_os = "linux")]
pub fn pick_file(title: &str, filters: &[(&str, &[&str])]) -> Option<PathBuf> {
    pick_impl(title, filters, false).into_iter().next()
}

#[cfg(target_os = "linux")]
pub fn pick_files(title: &str, filters: &[(&str, &[&str])]) -> Vec<PathBuf> {
    pick_impl(title, filters, true)
}

/// Диалог «Сохранить как…»: тот же стек (внешние утилиты → ленивый GTK3),
/// `default_name` — предзаполненное имя файла.
#[cfg(target_os = "linux")]
pub fn save_file(title: &str, filters: &[(&str, &[&str])], default_name: &str) -> Option<PathBuf> {
    match exec::save(title, filters, default_name) {
        Some(paths) => paths.into_iter().next(),
        None => gtk::save_impl(title, filters, default_name)
            .into_iter()
            .next(),
    }
}

/// Диалог выбора папки: тот же стек (внешние утилиты → ленивый GTK3).
#[cfg(target_os = "linux")]
pub fn pick_dir(title: &str) -> Option<PathBuf> {
    match exec::pick_dir(title) {
        Some(paths) => paths.into_iter().next(),
        None => gtk::dir_impl(title).into_iter().next(),
    }
}

/// Общая реализация Linux: внешние утилиты, при их отсутствии — GTK-бэкенд.
#[cfg(target_os = "linux")]
fn pick_impl(title: &str, filters: &[(&str, &[&str])], multiple: bool) -> Vec<PathBuf> {
    match exec::pick(title, filters, multiple) {
        Some(paths) => paths,
        None => gtk::pick_impl(title, filters, multiple),
    }
}

/// Глоб-шаблон для расширения: голое расширение (`"mkv"`) → `"*.mkv"`
/// (GTK/zenity/kdialog требуют именно wildcard-шаблон и по одному на вызов),
/// уже готовый шаблон с `*`/`?` — как есть.
#[cfg(target_os = "linux")]
pub(crate) fn glob_pattern(ext: &str) -> String {
    if ext.contains('*') || ext.contains('?') {
        ext.to_string()
    } else {
        format!("*.{ext}")
    }
}

#[cfg(not(target_os = "linux"))]
mod rfd_backend;
#[cfg(not(target_os = "linux"))]
pub use rfd_backend::{pick_dir, pick_file, pick_files, save_file};
