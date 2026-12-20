//! Файловые операции из плеера: корзина, «Показать в папке», открытие URL.
//!
//! Корзина: сначала XDG-спецификация вручную (та же ФС — переименование,
//! без запуска процессов), для чужих монтирований — фоллбэк `gio trash`
//! (переносит через монтирования и обновляет счётчики GVFS). Никаких
//! зависимостей и FFmpeg; дисковые операции — только из рабочих потоков
//! (инвариант №3).
//!
//! «Показать в папке»: Linux — `org.freedesktop.FileManager1.ShowItems`
//! через `dbus-send` (выделение файла), фоллбэк — `xdg-open` родительской
//! папки; Windows — `explorer /select`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Переместить файл в системную корзину. Возвращает новое расположение.
pub fn trash_file(path: &Path) -> anyhow::Result<PathBuf> {
    // Порядок: домашняя XDG-корзина (та же ФС — переименование) → корзина
    // того же монтирования `<mount>/.Trash-$uid` (спецификация XDG) →
    // фоллбэк `gio trash` (GVFS, перекрёстные устройства).
    let Some(home) = home_trash_dir() else {
        return gio_trash(path);
    };
    match trash_into(&home, path) {
        Ok(moved) => Ok(moved),
        Err(home_err) => {
            // Другое устройство: корзина на корне монтирования файла.
            if let Some(trash) = mount_trash_dir(path)
                && let Ok(moved) = trash_into(&trash, path)
            {
                return Ok(moved);
            }
            gio_trash(path)
                .map_err(|gio_err| anyhow::anyhow!("корзина: {home_err:#}; gio: {gio_err:#}"))
        }
    }
}

/// Корзина монтирования `<mount-root>/.Trash-$uid` (XDG: файлы вне домашней
/// ФС складываются в корзину на их устройстве). Корень ищется подъёмом по
/// родителям, пока не меняется номер устройства.
#[cfg(target_os = "linux")]
fn mount_trash_dir(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dev = path.metadata().ok()?.dev();
    let mut top = path.canonicalize().ok()?.parent()?.to_path_buf();
    loop {
        let parent = top.parent()?;
        match parent.metadata() {
            Ok(m) if m.dev() == dev => top = parent.to_path_buf(),
            _ => break,
        }
    }
    // SAFETY: getuid — безотказный системный вызов без инвариантов.
    let uid = unsafe { libc::getuid() };
    Some(top.join(format!(".Trash-{uid}")))
}

#[cfg(not(target_os = "linux"))]
fn mount_trash_dir(_path: &Path) -> Option<PathBuf> {
    None
}

/// Домашняя корзина `$XDG_DATA_HOME/Trash` (по умолчанию
/// `~/.local/share/Trash`). None — не удалось определить.
fn home_trash_dir() -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data_home.join("Trash"))
}

/// Переместить `path` в корзину `trash_dir` по XDG-спецификации:
/// `files/<имя>` + `info/<имя>.trashinfo` (путь и время удаления).
/// Коллизии имён разрешаются суффиксом «.2», «.3», …
fn trash_into(trash_dir: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("нет имени файла: {}", path.display()))?;
    let files = trash_dir.join("files");
    let info = trash_dir.join("info");
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;

    // Свободное имя: files/a.jpg занят → a.2.jpg (расширение сохраняется).
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    let mut target = files.join(name);
    let mut n = 1;
    while target.exists()
        || info
            .join(format!(
                "{}.trashinfo",
                target.file_name().and_then(|n| n.to_str()).unwrap_or(name)
            ))
            .exists()
    {
        n += 1;
        let suffixed = match ext {
            Some(e) => format!("{stem}.{n}.{e}"),
            None => format!("{stem}.{n}"),
        };
        target = files.join(suffixed);
    }
    let target_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name)
        .to_string();

    std::fs::rename(path, &target).map_err(|err| {
        // EXDEV (другое устройство) и прочее — наверх, к фоллбэку gio.
        anyhow::anyhow!("rename в {}: {err}", files.display())
    })?;

    let trashinfo = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(
            &path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .display()
                .to_string()
        ),
        deletion_date(),
    );
    std::fs::write(info.join(format!("{target_name}.trashinfo")), trashinfo)?;
    Ok(target)
}

/// Фоллбэк `gio trash`: перекрёстные устройства, GVFS-монтирования.
fn gio_trash(path: &Path) -> anyhow::Result<PathBuf> {
    if !crate::paths::which("gio") {
        anyhow::bail!("gio не найден в PATH");
    }
    let status = std::process::Command::new("gio")
        .arg("trash")
        .arg(path)
        .status()
        .map_err(|err| anyhow::anyhow!("запуск gio: {err}"))?;
    if status.success() {
        Ok(path.to_path_buf())
    } else {
        anyhow::bail!(
            "gio trash завершился с ошибкой ({}) для {}",
            status,
            path.display()
        )
    }
}

/// Дата/время удаления в формате ISO 8601 локального времени
/// («2026-11-16T10:30:00»).
fn deletion_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}

/// Гражданская дата/время из unix-времени UTC (алгоритм Говарда Хиннанта,
/// без chrono; для .trashinfo допустимо локальное «или UTC» — менеджеры
/// корзин принимают оба).
fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, s) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );
    // days с 1970-01-01; сдвиг в эру Хиннанта.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, h, mi, s)
}

/// Percent-кодирование для `Path=` в .trashinfo (RFC 2396: всё кроме
/// незарезервированных символов и `/`).
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

/// «Показать в папке»: файловый менеджер с выделением файла; фоллбэк —
/// открытие родительской папки. Возвращает false, если ничего не удалось.
pub fn show_in_file_manager(path: &Path) -> bool {
    platform_show_in_file_manager(path)
}

#[cfg(target_os = "linux")]
fn platform_show_in_file_manager(path: &Path) -> bool {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let uri = format!("file://{}", percent_encode(&abs.display().to_string()));
    // org.freedesktop.FileManager1: выделение файла в файловом менеджере.
    let dbus_ok = std::process::Command::new("dbus-send")
        .args([
            "--session",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("array:string:{uri}"),
            "string:",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if dbus_ok {
        return true;
    }
    // Фоллбэк: открыть родительскую папку.
    if let Some(parent) = abs.parent() {
        return std::process::Command::new("xdg-open")
            .arg(parent)
            .status()
            .is_ok_and(|s| s.success());
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn platform_show_in_file_manager(path: &Path) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = path.parent() {
            return open_url(&format!("file://{}", parent.display()));
        }
        false
    }
}

/// Открыть URL (карта OpenStreetMap) в системном браузере.
pub fn open_url(url: &str) -> bool {
    platform_open_url(url)
}

#[cfg(target_os = "linux")]
fn platform_open_url(url: &str) -> bool {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .is_ok()
}

#[cfg(target_os = "macos")]
fn platform_open_url(url: &str) -> bool {
    std::process::Command::new("open").arg(url).spawn().is_ok()
}

#[cfg(windows)]
fn platform_open_url(url: &str) -> bool {
    std::process::Command::new("cmd")
        .args(["/c", "start", "", url])
        .spawn()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// XDG-корзина: файл переехал в files/, рядом .trashinfo с Path и
    /// DeletionDate; исходного файла больше нет.
    #[test]
    fn trash_moves_file_and_writes_trashinfo() {
        let dir = std::env::temp_dir().join("koma-test-trash");
        let trash = dir.join("Trash");
        std::fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("фото лето.jpg");
        std::fs::write(&photo, b"jpeg-bytes").unwrap();

        let moved = trash_into(&trash, &photo).expect("файл перемещён в корзину");
        assert!(moved.starts_with(trash.join("files")));
        assert_eq!(moved.file_name().unwrap(), "фото лето.jpg");
        assert!(!photo.exists(), "исходного файла больше нет");

        let info_path = trash.join("info/фото лето.jpg.trashinfo");
        let info = std::fs::read_to_string(&info_path).unwrap();
        assert!(info.starts_with("[Trash Info]\n"), "{info}");
        assert!(info.contains("Path="), "{info}");
        // Дата в формате ISO 8601.
        let date_line = info
            .lines()
            .find(|l| l.starts_with("DeletionDate="))
            .unwrap();
        let date = &date_line["DeletionDate=".len()..];
        assert_eq!(date.len(), 19, "YYYY-MM-DDTHH:MM:SS: {date}");
        assert_eq!(&date[4..5], "-");
        assert_eq!(&date[10..11], "T");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Коллизия имён: второй файл с тем же именем получает суффикс.
    #[test]
    fn trash_resolves_name_collisions() {
        let dir = std::env::temp_dir().join("koma-test-trash-collide");
        let trash = dir.join("Trash");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("img.png");
        std::fs::write(&a, b"one").unwrap();
        let first = trash_into(&trash, &a).unwrap();
        std::fs::write(&a, b"two").unwrap();
        let second = trash_into(&trash, &a).unwrap();

        assert_ne!(first, second, "имена в files/ различаются");
        assert!(first.exists() && second.exists());
        assert!(
            second
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains(".2.")
        );
        // У каждого — свой trashinfo.
        assert!(trash.join("info/img.png.trashinfo").exists());
        assert!(
            trash
                .join("info")
                .join(format!(
                    "{}.trashinfo",
                    second.file_name().unwrap().to_string_lossy()
                ))
                .exists()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Path в .trashinfo percent-кодирует пробелы и не-ASCII.
    #[test]
    fn percent_encode_escapes_specials() {
        assert_eq!(
            percent_encode("/home/user/фото 1.jpg"),
            "/home/user/%D1%84%D0%BE%D1%82%D0%BE%201.jpg"
        );
        assert_eq!(percent_encode("plain/path.png"), "plain/path.png");
        assert_eq!(percent_encode("a&b#c"), "a%26b%23c");
    }

    /// Гражданская дата из unix-времени: известные точки.
    #[test]
    fn civil_date_conversion() {
        // 2026-11-16 00:00:00 UTC = 1794787200.
        assert_eq!(civil_from_unix(1_794_787_200), (2026, 11, 16, 0, 0, 0));
        // Эпоха.
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        // Високосный февраль: 2024-02-29 12:34:56 UTC = 1709210096.
        assert_eq!(civil_from_unix(1_709_210_096), (2024, 2, 29, 12, 34, 56));
    }
}
