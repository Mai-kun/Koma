//! Диалог открытия файла через внешние утилиты zenity / kdialog (Linux).
//!
//! Внешний процесс управляет собственным циклом GTK/Qt: окно диалога
//! гарантированно закрывается по Cancel/Esc/выбору файла на Wayland — нет
//! конфликта с циклом `winit`, который крутится в этом же процессе (см.
//! модуль `gtk` — dlopen-вариант работает только как запасной).
//!
//! `pick` возвращает `None`, если ни `zenity`, ни `kdialog` не найдены в
//! PATH — вызывающий (`mod.rs`) откатывается на GTK-бэкенд.

use std::path::PathBuf;
use std::process::Command;

/// Результат: `None` — утилит нет; `Some` — диалог завершён (пустой `Vec` =
/// отмена). Ошибка запуска найденной утилиты деградирует в отмену.
pub fn pick(title: &str, filters: &[(&str, &[&str])], multiple: bool) -> Option<Vec<PathBuf>> {
    if which("zenity") {
        return zenity_pick(title, filters, multiple).ok();
    }
    if which("kdialog") {
        return kdialog_pick(title, filters, multiple).ok();
    }
    tracing::debug!(target: "app", "zenity/kdialog не найдены — откат на GTK-диалог");
    None
}

/// Диалог сохранения (Save As): тот же принцип, что и `pick`.
/// `default_name` — предзаполненное имя файла.
pub fn save(title: &str, filters: &[(&str, &[&str])], default_name: &str) -> Option<Vec<PathBuf>> {
    if which("zenity") {
        return zenity_save(title, filters, default_name).ok();
    }
    if which("kdialog") {
        return kdialog_save(title, filters, default_name).ok();
    }
    tracing::debug!(target: "app", "zenity/kdialog не найдены — откат на GTK-диалог сохранения");
    None
}

/// Диалог выбора папки: zenity `--directory` / kdialog `--getexistingdirectory`.
pub fn pick_dir(title: &str) -> Option<Vec<PathBuf>> {
    if which("zenity") {
        return zenity_dir(title).ok();
    }
    if which("kdialog") {
        return kdialog_dir(title).ok();
    }
    tracing::debug!(target: "app", "zenity/kdialog не найдены — откат на GTK-диалог папки");
    None
}

/// zenity: выбор папки (`--directory`, без фильтров).
fn zenity_dir(title: &str) -> anyhow::Result<Vec<PathBuf>> {
    let out = Command::new("zenity")
        .args(["--file-selection", "--directory", "--title", title])
        .output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(parse_paths(&String::from_utf8_lossy(&out.stdout)))
}

/// kdialog: выбор папки.
fn kdialog_dir(title: &str) -> anyhow::Result<Vec<PathBuf>> {
    let out = Command::new("kdialog")
        .args(["--title", title, "--getexistingdirectory", "."])
        .output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(parse_paths(&String::from_utf8_lossy(&out.stdout)))
}

/// Есть ли исполняемый файл в PATH.
pub(crate) fn which(bin: &str) -> bool {
    crate::paths::which(bin)
}

/// zenity: `--file-selection` с фильтрами `--file-filter="Имя | *.a *.b"`.
fn zenity_pick(
    title: &str,
    filters: &[(&str, &[&str])],
    multiple: bool,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut cmd = Command::new("zenity");
    cmd.arg("--file-selection").arg("--title").arg(title);
    if multiple {
        cmd.arg("--multiple").arg("--separator=\n");
    }
    for (name, pats) in filters {
        let globs: Vec<String> = pats
            .iter()
            .map(|p| crate::dialog::glob_pattern(p))
            .collect();
        cmd.arg(format!("--file-filter={name} | {}", globs.join(" ")));
    }
    // Список фильтров ограничивает видимые файлы — нужен «выход» из фильтра.
    cmd.arg("--file-filter=Все файлы | *");
    let out = cmd.output()?;
    if !out.status.success() {
        // Отмена (exit 1) или ошибка — без результатов.
        return Ok(Vec::new());
    }
    Ok(parse_paths(&String::from_utf8_lossy(&out.stdout)))
}

/// kdialog: `--getopenfilename . "шаблоны|Имя\n…"`, несколько — `--multiple`.
fn kdialog_pick(
    title: &str,
    filters: &[(&str, &[&str])],
    multiple: bool,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut cmd = Command::new("kdialog");
    cmd.arg("--title").arg(title);
    // Формат фильтра Qt: "*.a *.b|Имя", группы — через \n.
    let mut filter: Vec<String> = filters
        .iter()
        .map(|(name, pats)| {
            let globs: Vec<String> = pats
                .iter()
                .map(|p| crate::dialog::glob_pattern(p))
                .collect();
            format!("{}|{name}", globs.join(" "))
        })
        .collect();
    filter.push("*|Все файлы".into());
    cmd.arg("--getopenfilename").arg(".").arg(filter.join("\n"));
    if multiple {
        cmd.arg("--multiple");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    // --multiple возвращает строки путей или file://-URL — по одному в строке.
    Ok(parse_paths(&String::from_utf8_lossy(&out.stdout)))
}

/// Разобрать вывод утилиты: по пути на строку; `file://`-URL декодируются.
fn parse_paths(stdout: &str) -> Vec<PathBuf> {
    stdout
        .lines()
        .filter_map(crate::paths::uri_or_plain_path)
        .map(PathBuf::from)
        .collect()
}

/// zenity: `--file-selection --save` + `--filename` (стартовое имя) +
/// `--confirm-overwrite` (запрос при перезаписи существующего файла).
fn zenity_save(
    title: &str,
    filters: &[(&str, &[&str])],
    default_name: &str,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut cmd = Command::new("zenity");
    cmd.arg("--file-selection")
        .arg("--save")
        .arg("--confirm-overwrite")
        .arg("--filename")
        .arg(default_name)
        .arg("--title")
        .arg(title);
    for (name, pats) in filters {
        let globs: Vec<String> = pats
            .iter()
            .map(|p| crate::dialog::glob_pattern(p))
            .collect();
        cmd.arg(format!("--file-filter={name} | {}", globs.join(" ")));
    }
    cmd.arg("--file-filter=Все файлы | *");
    let out = cmd.output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(parse_paths(&String::from_utf8_lossy(&out.stdout)))
}

/// kdialog: `--getsavefilename . "шаблоны|Имя"` (перезапись подтверждает сам).
fn kdialog_save(
    title: &str,
    filters: &[(&str, &[&str])],
    default_name: &str,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut cmd = Command::new("kdialog");
    cmd.arg("--title").arg(title);
    let mut filter: Vec<String> = filters
        .iter()
        .map(|(name, pats)| {
            let globs: Vec<String> = pats
                .iter()
                .map(|p| crate::dialog::glob_pattern(p))
                .collect();
            format!("{}|{name}", globs.join(" "))
        })
        .collect();
    filter.push("*|Все файлы".into());
    cmd.arg("--getsavefilename")
        .arg(default_name)
        .arg(filter.join("\n"));
    let out = cmd.output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(parse_paths(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::parse_paths;

    #[test]
    fn parse_paths_lines_and_urls() {
        let paths = parse_paths("file:///home/user/pic%20name.png\n/tmp/a.flac\n\n");
        assert_eq!(paths.len(), 2);
        assert_eq!(
            paths[0],
            std::path::PathBuf::from("/home/user/pic name.png")
        );
        assert_eq!(paths[1], std::path::PathBuf::from("/tmp/a.flac"));
    }

    #[test]
    fn parse_paths_empty_on_cancel() {
        assert!(parse_paths("").is_empty());
        assert!(parse_paths("\n").is_empty());
    }
}
