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

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Serialize only the final source check and mutation across Koma workers.
static COMMIT: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileVersion {
    len: u64,
    modified: SystemTime,
    identity: (u64, u64),
}

impl FileVersion {
    pub(crate) fn supports_bookmark(self) -> bool {
        self.modified >= UNIX_EPOCH
    }

    /// Read all version fields from the actual open source handle, rather
    /// than looking up its path again between metadata and identity checks.
    pub(crate) fn from_file(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("Not a regular file"));
        }
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(windows)]
            identity: windows_file_id(file)?,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            },
        })
    }

    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(io::Error::other(format!(
                "не обычный файл: {}",
                path.display()
            )));
        }
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(windows)]
            identity: windows_file_id(&File::open(path)?)?,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            },
        })
    }

    pub(crate) fn verify(self, path: &Path) -> anyhow::Result<()> {
        anyhow::ensure!(
            self == Self::read(path)?,
            "Файл изменился на диске. Откройте его заново: {}",
            path.display()
        );
        Ok(())
    }
}

#[cfg(windows)]
fn windows_file_id(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    // Windows SDK fileapi.h, BY_HANDLE_FILE_INFORMATION. Each FILETIME
    // is two DWORDs, including its 4-byte alignment.
    #[repr(C)]
    #[derive(Default)]
    struct HandleInfo {
        attributes: u32,
        times: [[u32; 2]; 3],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: RawHandle, info: *mut HandleInfo) -> i32;
    }
    let mut info = HandleInfo::default();
    // SAFETY: the File owns the handle and info is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.volume),
        u64::from(info.index_high) << 32 | u64::from(info.index_low),
    ))
}

/// A synchronized sibling file. A failed writer, cancellation or failed
/// publication only removes our own temporary, never the requested output.
pub(crate) struct StagedFile {
    path: Option<PathBuf>,
    identity: (u64, u64),
    version: Option<FileVersion>,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else { return };
        // A failed writer can leave partial data. Check ownership even then.
        if let Err(err) = self.check(&path).and_then(|_| fs::remove_file(&path)) {
            tracing::warn!(path = %path.display(), %err, "не удалось удалить временный файл");
        }
    }
}

impl StagedFile {
    fn reserve(path: PathBuf, file: &File) -> io::Result<Self> {
        #[cfg(windows)]
        let identity = windows_file_id(file)?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata()?;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            path: Some(path),
            identity,
            version: None,
        })
    }

    fn check(&self, path: &Path) -> io::Result<FileVersion> {
        let actual = FileVersion::read(path)?;
        if actual.identity != self.identity || self.version.is_some_and(|v| v != actual) {
            return Err(io::Error::other("временный файл изменён"));
        }
        Ok(actual)
    }

    pub(crate) fn write(
        target: &Path,
        writer: impl FnOnce(&mut File, &Path) -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut opts = OpenOptions::new();
        opts.create_new(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let (path, mut file) = loop {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = target.with_file_name(format!(".koma-{}-{id}.tmp", std::process::id()));
            match opts.open(&path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                result => break (path, result?),
            }
        };
        let mut stage = Self::reserve(path.clone(), &file)?;
        let written = writer(&mut file, &path).and_then(|_| file.sync_all().map_err(Into::into));
        // Windows may defer the final modification time until close.
        drop(file);
        written?;
        stage.version = Some(stage.check(&path)?);
        Ok(stage)
    }

    pub(crate) fn bytes(target: &Path, data: &[u8]) -> anyhow::Result<Self> {
        Self::write(target, |file, _| Ok(file.write_all(data)?))
    }

    /// Exercise the actual no-replace operation on a disposable sibling.
    /// Keep the guard after moving it so cleanup still verifies our inode.
    #[cfg(target_os = "linux")]
    pub(crate) fn probe_publication(target: &Path) -> anyhow::Result<()> {
        let mut probe = Self::bytes(target, &[])?;
        let from = probe
            .path
            .as_deref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let to = from.with_extension("probe");
        anyhow::ensure!(to != target, "Выберите другое имя файла");
        probe.check(from)?;
        move_new(from, &to)?;
        probe.path = Some(to.clone());
        probe.check(&to)?;
        Ok(())
    }

    pub(crate) fn publish_new(&mut self, target: &Path) -> io::Result<()> {
        let path = self.path.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
        self.check(path)?;
        move_new(path, target)?;
        self.path = None;
        Ok(())
    }

    pub(crate) fn replace(
        mut self,
        target: &Path,
        version: FileVersion,
    ) -> anyhow::Result<FileVersion> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("файл уже сохранён"))?;
        let _lock = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let permissions = fs::symlink_metadata(target)?.permissions();
        anyhow::ensure!(!permissions.readonly(), "файл только для чтения");
        self.check(path)?;
        fs::set_permissions(path, permissions)?;
        version.verify(target)?;
        let replacement = self.check(path)?;
        fs::rename(path, target)?;
        self.path = None;
        Ok(replacement)
    }
}

/// Unlike std::fs::rename these operations reject existing directory entries,
/// including dangling symlinks. Never fall back to check-then-rename.
#[cfg(windows)]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let mut units: Vec<_> = path.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        units.push(0);
        Ok(units)
    };
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: NUL-terminated UTF-16 paths live through the call. Flags 0
    // disallow both target replacement and cross-volume copy/delete.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both paths are live C strings. One atomic exclusive rename.
    let result = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL)
        }
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn valid_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', ':', '\0']) && !name.ends_with(['.', ' '])
}

pub(crate) fn rename_image(path: &Path, target: &Path, version: FileVersion) -> anyhow::Result<()> {
    use crate::render::image_edit::ExportFormat;
    anyhow::ensure!(
        path.parent() == target.parent()
            && target
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(valid_file_name),
        "недопустимое имя файла"
    );
    let ext = |p: &Path| {
        p.extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let (old, new) = (ext(path), ext(target));
    anyhow::ensure!(
        old == new
            || (ExportFormat::from_extension(&old).is_some()
                && ExportFormat::from_extension(&old) == ExportFormat::from_extension(&new)),
        "Для изменения формата используйте «Сохранить как…»"
    );
    let _lock = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    version.verify(path)?;
    move_new(path, target)?;
    Ok(())
}

/// Переместить файл в системную корзину. Возвращает новое расположение.
pub fn trash_file(path: &Path, version: FileVersion) -> anyhow::Result<PathBuf> {
    let path = &std::path::absolute(path)?;
    version.verify(path)?;
    // Порядок: домашняя XDG-корзина (та же ФС — переименование) → корзина
    // того же монтирования `<mount>/.Trash-$uid` (спецификация XDG) →
    // фоллбэк `gio trash` (GVFS, перекрёстные устройства).
    let Some(home) = home_trash_dir() else {
        return gio_trash(path, version);
    };
    match trash_into(&home, path, version) {
        Ok(moved) => Ok(moved),
        Err(home_err)
            if home_err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::CrossesDevices) =>
        {
            // Другое устройство: корзина на корне монтирования файла.
            if let Some(trash) = mount_trash_dir(path)
                && let Ok(moved) = trash_into(&trash, path, version)
            {
                return Ok(moved);
            }
            gio_trash(path, version)
                .map_err(|gio_err| anyhow::anyhow!("корзина: {home_err:#}; gio: {gio_err:#}"))
        }
        Err(err) => Err(err),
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
fn trash_into(trash_dir: &Path, path: &Path, version: FileVersion) -> anyhow::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("нет имени файла: {}", path.display()))?;
    let files = trash_dir.join("files");
    let info = trash_dir.join("info");
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;

    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path.extension().and_then(|s| s.to_str());
    let original = path.canonicalize()?;
    let original = original
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("путь не в UTF-8"))?;
    let trashinfo = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(original),
        deletion_date(),
    );
    for n in 1u64.. {
        let candidate = match (n, ext) {
            (1, _) => name.to_owned(),
            (_, Some(e)) => format!("{stem}.{n}.{e}"),
            _ => format!("{stem}.{n}"),
        };
        let target = files.join(&candidate);
        let restore = info.join(format!("{candidate}.trashinfo"));
        let mut metadata = match File::create_new(&restore) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        let mut reservation = StagedFile::reserve(restore.clone(), &metadata)?;
        let written = metadata
            .write_all(trashinfo.as_bytes())
            .and_then(|_| metadata.sync_all());
        drop(metadata);
        written?;
        reservation.version = Some(reservation.check(&restore)?);
        let _lock = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        reservation.check(&restore)?;
        version.verify(path)?;
        match move_new(path, &target) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
            Ok(()) => {
                reservation.path = None;
                return Ok(target);
            }
        }
    }
    anyhow::bail!("нет свободного имени в корзине")
}

/// Фоллбэк `gio trash`: перекрёстные устройства, GVFS-монтирования.
fn gio_trash(path: &Path, version: FileVersion) -> anyhow::Result<PathBuf> {
    if !crate::paths::which("gio") {
        anyhow::bail!("gio не найден в PATH");
    }
    let _lock = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    version.verify(path)?;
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
    // Delegate the link directly to the interactive shell. Preserve query
    // characters such as & without an intermediate command interpreter.
    std::env::var_os("SystemRoot").is_some_and(|root| {
        std::process::Command::new(PathBuf::from(root).join("explorer.exe"))
            .arg(url)
            .spawn()
            .is_ok()
    })
}

#[cfg(test)]
pub(crate) fn test_dir() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    loop {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("koma-test-{}-{id}", std::process::id()));
        match fs::create_dir(&path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => {
                result.unwrap();
                return path;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_and_stale_replacement_leave_original_untouched() {
        let dir = test_dir();
        let path = dir.join("picture.png");
        fs::write(&path, b"original").unwrap();
        let old = FileVersion::read(&path).unwrap();
        let failed = StagedFile::write(&path, |file, _| {
            file.write_all(b"partial")?;
            anyhow::bail!("simulated disk full")
        });
        assert!(failed.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        let stale = StagedFile::bytes(&path, b"stale").unwrap();
        let new = StagedFile::bytes(&path, b"new")
            .unwrap()
            .replace(&path, old)
            .unwrap();
        new.verify(&path).unwrap();
        assert!(stale.replace(&path, old).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exchanged_temporary_is_never_published_or_removed() {
        let dir = test_dir();
        let original = dir.join("фото.png");
        let copy = dir.join("копия.png");
        fs::write(&original, b"source").unwrap();
        let version = FileVersion::read(&original).unwrap();
        let mut stage = StagedFile::bytes(&original, b"edited").unwrap();
        let temporary = stage.path.clone().unwrap();
        fs::rename(&temporary, dir.join("moved")).unwrap();
        fs::write(&temporary, b"other!").unwrap();
        File::options()
            .write(true)
            .open(&temporary)
            .unwrap()
            .set_modified(stage.version.unwrap().modified)
            .unwrap();
        assert!(stage.publish_new(&copy).is_err());
        assert!(!copy.exists());
        assert!(stage.replace(&original, version).is_err());
        assert_eq!(fs::read(&original).unwrap(), b"source");
        assert_eq!(fs::read(&temporary).unwrap(), b"other!");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_publication_preserves_later_writes() {
        let dir = test_dir();
        let copy = dir.join("копия.png");
        let mut stage = StagedFile::bytes(&copy, b"output").unwrap();
        let temporary = stage.path.clone().unwrap();
        fs::write(&temporary, b"changed").unwrap();
        assert!(stage.publish_new(&copy).is_err());
        drop(stage);
        assert!(!copy.exists());
        assert_eq!(fs::read(temporary).unwrap(), b"changed");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn sharing_violation_during_commit_keeps_source_and_removes_stage() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = test_dir();
        let source = dir.join("locked.png");
        fs::write(&source, b"source").unwrap();
        let version = FileVersion::read(&source).unwrap();
        let stage = StagedFile::bytes(&source, b"edited").unwrap();
        // FILE_SHARE_READ denies delete/rename but permits version checks.
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&source)
            .unwrap();
        version.verify(&source).unwrap();
        assert!(stage.replace(&source, version).is_err());
        drop(lock);
        assert_eq!(fs::read(source).unwrap(), b"source");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rename_refuses_collisions_conversions_and_changed_source() {
        let dir = test_dir();
        let path = dir.join("picture.png");
        let target = dir.join("other.png");
        fs::write(&path, b"original").unwrap();
        fs::write(&target, b"other").unwrap();
        let old = FileVersion::read(&path).unwrap();
        assert!(rename_image(&path, &target, old).is_err());
        assert!(rename_image(&path, &target.with_extension("jpg"), old).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"other");
        assert_eq!(fs::read(&path).unwrap(), b"original");
        let new = dir.join("free.png");
        fs::write(&path, b"edited").unwrap();
        assert!(rename_image(&path, &new, old).is_err());
        rename_image(&path, &new, FileVersion::read(&path).unwrap()).unwrap();
        assert_eq!(fs::read(new).unwrap(), b"edited");
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_trash_metadata_cannot_move_the_source() {
        let dir = test_dir();
        let trash = dir.join("Trash");
        fs::create_dir(&trash).unwrap();
        fs::write(trash.join("info"), b"blocked").unwrap();
        let path = dir.join("picture.png");
        fs::write(&path, b"original").unwrap();
        assert!(trash_into(&trash, &path, FileVersion::read(&path).unwrap()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(trash.join("files")).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trash_rolls_back_reserved_metadata_when_the_source_changes() {
        let dir = test_dir();
        let trash = dir.join("Trash");
        let path = dir.join("same.png");
        fs::write(&path, b"old").unwrap();
        let version = FileVersion::read(&path).unwrap();
        fs::write(&path, b"new data").unwrap();
        assert!(trash_into(&trash, &path, version).is_err());
        assert_eq!(fs::read(path).unwrap(), b"new data");
        assert_eq!(fs::read_dir(trash.join("info")).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    /// XDG-корзина: файл переехал в files/, рядом .trashinfo с Path и
    /// DeletionDate; исходного файла больше нет.
    #[test]
    fn trash_moves_file_and_writes_trashinfo() {
        let dir = test_dir();
        let trash = dir.join("Trash");
        std::fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("фото лето.jpg");
        std::fs::write(&photo, b"jpeg-bytes").unwrap();

        let abs = photo.canonicalize().unwrap();
        let moved = trash_into(&trash, &photo, FileVersion::read(&photo).unwrap())
            .expect("файл перемещён в корзину");
        assert!(moved.starts_with(trash.join("files")));
        assert_eq!(moved.file_name().unwrap(), "фото лето.jpg");
        assert!(!photo.exists(), "исходного файла больше нет");

        let info_path = trash.join("info/фото лето.jpg.trashinfo");
        let info = std::fs::read_to_string(&info_path).unwrap();
        assert!(info.starts_with("[Trash Info]\n"), "{info}");
        assert!(
            info.contains(&format!("Path={}\n", percent_encode(abs.to_str().unwrap()))),
            "{info}"
        );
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
        let dir = test_dir();
        let trash = dir.join("Trash");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("img.png");
        std::fs::write(&a, b"one").unwrap();
        let first = trash_into(&trash, &a, FileVersion::read(&a).unwrap()).unwrap();
        std::fs::write(&a, b"two").unwrap();
        let second = trash_into(&trash, &a, FileVersion::read(&a).unwrap()).unwrap();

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
