//! Диалоги открытия файлов через `rfd` (не-Linux платформы):
//! Windows — IFileDialog (COM), macOS — NSOpenPanel.
//! Фичи Linux-бэкендов rfd (gtk3 / xdg-portal) не включены — не нужны.

use std::path::PathBuf;

/// Открыть один файл. `filters` — пары (имя фильтра, расширения без точки).
pub fn pick_file(title: &str, filters: &[(&str, &[&str])]) -> Option<PathBuf> {
    let mut fd = rfd::FileDialog::new().set_title(title);
    for (name, exts) in filters {
        fd = fd.add_filter(name, exts);
    }
    fd.pick_file()
}

/// Открыть несколько файлов.
pub fn pick_files(title: &str, filters: &[(&str, &[&str])]) -> Vec<PathBuf> {
    let mut fd = rfd::FileDialog::new().set_title(title);
    for (name, exts) in filters {
        fd = fd.add_filter(name, exts);
    }
    fd.pick_files().unwrap_or_default()
}

/// Диалог «Сохранить как…» (IFileDialog / NSSavePanel) с перезаписью имени.
pub fn save_file(
    title: &str,
    filters: &[(&str, &[&str])],
    default_name: &str,
) -> Option<PathBuf> {
    let mut fd = rfd::FileDialog::new()
        .set_title(title)
        .set_file_name(default_name);
    for (name, exts) in filters {
        fd = fd.add_filter(name, exts);
    }
    fd.save_file()
}

/// Диалог выбора папки (IFileDialog FOS_PICKFOLDERS / NSOpenPanel).
pub fn pick_dir(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}
