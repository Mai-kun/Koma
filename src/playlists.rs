//! User-authored audio and mixed media lists are independent from the current playback queue.
//! Only Play publishes a snapshot. All profile and media I/O runs off the UI.
use crate::{
    MainWindow, PlaylistEntry, SavedLists, dialog,
    files::{FileVersion, StagedFile},
    router::{self, MediaKind},
    storage::Store,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

const MAX_LISTS: usize = 128;
const MAX_TRACKS: usize = 4096;
const MAX_PATH: usize = 4096;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    Audio,
    Mixed,
}
impl Scope {
    fn index(self) -> usize {
        if self == Self::Audio { 0 } else { 1 }
    }
    fn from_index(index: i32) -> Self {
        if index == 1 { Self::Mixed } else { Self::Audio }
    }
    fn allows(self, path: &Path) -> bool {
        local_path(path)
            && match router::classify_extension(path) {
                Some(MediaKind::Audio) => true,
                Some(MediaKind::Image | MediaKind::Video) => self == Self::Mixed,
                None => false,
            }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Track {
    id: i32,
    path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Playlist {
    id: i32,
    name: String,
    tracks: Vec<Track>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Library {
    version: u32,
    next_id: i32,
    active: Option<i32>,
    lists: Vec<Playlist>,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 1,
            active: None,
            lists: vec![],
        }
    }
}

fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.chars().count() <= 80
        && !name.contains(char::is_control)
}

impl Library {
    fn current(&self) -> Option<usize> {
        self.lists
            .iter()
            .position(|list| Some(list.id) == self.active)
    }

    fn validate(&self, scope: Scope) -> Result<()> {
        ensure!(
            self.version == 1 && self.next_id > 0 && self.lists.len() <= MAX_LISTS,
            "Недопустимый формат плейлистов"
        );
        ensure!(
            self.current().is_some() || (self.lists.is_empty() && self.active.is_none()),
            "Плейлист не найден"
        );
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        let mut total = 0;
        for list in &self.lists {
            ensure!(name_ok(&list.name), "Введите название от 1 до 80 символов");
            ensure!(
                names.insert(list.name.to_lowercase()),
                "Плейлист с таким названием уже есть"
            );
            ensure!(
                (1..self.next_id).contains(&list.id) && ids.insert(list.id),
                "Повтор идентификатора"
            );
            total += list.tracks.len();
            ensure!(
                total <= MAX_TRACKS,
                "Лимит: {MAX_TRACKS} треков во всех плейлистах"
            );
            for track in &list.tracks {
                ensure!(
                    (1..self.next_id).contains(&track.id) && ids.insert(track.id),
                    "Повтор идентификатора"
                );
                ensure!(
                    scope.allows(&track.path),
                    "Плейлист содержит некорректный путь"
                );
            }
        }
        Ok(())
    }

    fn allocate(&mut self) -> Result<i32> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).context("Исчерпаны идентификаторы")?;
        Ok(id)
    }

    fn create(&mut self, name: &str) -> Result<()> {
        ensure!(
            self.lists.len() < MAX_LISTS,
            "Лимит: {MAX_LISTS} плейлистов"
        );
        let id = self.allocate()?;
        self.lists.push(Playlist {
            id,
            name: name.trim().into(),
            tracks: vec![],
        });
        self.active = Some(id);
        Ok(())
    }

    fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> Result<()> {
        let index = self.current().context("Выберите плейлист")?;
        let mut total = self
            .lists
            .iter()
            .map(|list| list.tracks.len())
            .sum::<usize>();
        for path in paths {
            total += 1;
            ensure!(
                total <= MAX_TRACKS,
                "Лимит: {MAX_TRACKS} треков во всех плейлистах"
            );
            let id = self.allocate()?;
            self.lists[index].tracks.push(Track { id, path });
        }
        Ok(())
    }

    fn edit(&mut self, op: &str, id: i32, arg: &str) -> Result<()> {
        let index = self.current().context("Выберите плейлист")?;
        let list = &mut self.lists[index];
        match op {
            "rename" => list.name = arg.trim().into(),
            "delete" => {
                self.lists.remove(index);
                self.active = self.lists.first().map(|item| item.id);
            }
            "clear" => list.tracks.clear(),
            "up" | "down" | "remove" => {
                let items = &mut list.tracks;
                let pos = items
                    .iter()
                    .position(|track| track.id == id)
                    .context("Трек не найден")?;
                match op {
                    "remove" => {
                        items.remove(pos);
                    }
                    "up" if pos > 0 => items.swap(pos, pos - 1),
                    "down" if pos + 1 < items.len() => items.swap(pos, pos + 1),
                    _ => {}
                }
            }
            _ => bail!("Неизвестная команда"),
        }
        Ok(())
    }
}

// No URI schemes, UNC, ADS, root-relative or device paths. Imported paths
// are resolved lexically. Parsing never opens a track, even for metadata.
fn local_path(path: &Path) -> bool {
    let Some(s) = path.to_str() else { return false };
    if !path.is_absolute()
        || s.len() > MAX_PATH
        || s.contains(char::is_control)
        || s.starts_with('\\')
        || s.starts_with("//")
    {
        return false;
    }
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return false;
    }
    path.components().all(|part| match part {
        Component::Normal(seg) => {
            let name = seg.to_string_lossy();
            if name.contains([':', '\\']) || name.ends_with(['.', ' ']) {
                return false;
            }
            // DOS device names can also occur before an ordinary extension.
            let stem = name
                .split('.')
                .next()
                .unwrap_or("")
                .trim_end()
                .to_ascii_uppercase();
            let port = stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"));
            !matches!(
                stem.as_str(),
                "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
            ) && !port.is_some_and(|s| {
                matches!(
                    s,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        }
        Component::RootDir | Component::Prefix(_) => true,
        _ => false,
    })
}

fn resolve(base: &Path, entry: &str, scope: Scope) -> Option<PathBuf> {
    if entry.len() > MAX_PATH
        || entry.starts_with('\\')
        || entry.starts_with("//")
        || entry.contains(char::is_control)
    {
        return None;
    }
    let entry = entry.replace('\\', "/");
    let path = Path::new(&entry);
    if !path.is_absolute() && (path.has_root() || entry.contains(':')) {
        return None;
    }
    let mut resolved = if path.is_absolute() {
        PathBuf::new()
    } else {
        base.to_path_buf()
    };
    for part in path.components() {
        match part {
            Component::ParentDir if !resolved.pop() => return None,
            Component::ParentDir | Component::CurDir => {}
            _ => resolved.push(part),
        }
    }
    scope.allows(&resolved).then_some(resolved)
}

// Check the drive before touching *any* path component, then reject redirects
// one component at a time. Never follow links when building the play queue.
pub(crate) fn plain_local(path: &Path) -> bool {
    if !local_path(path) {
        return false;
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDriveTypeW(root: *const u16) -> u32;
        }
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        let std::path::Prefix::Disk(disk) = prefix.kind() else {
            return false;
        };
        let root = [disk as u16, b':' as u16, b'\\' as u16, 0];
        // SAFETY: root is a NUL-terminated drive root, live for this call.
        if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5 | 6) {
            return false;
        }
    }
    let mut partial = PathBuf::new();
    for component in path.components() {
        partial.push(component);
        if matches!(component, Component::Normal(_)) {
            let Ok(meta) = fs::symlink_metadata(&partial) else {
                return false;
            };
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return false;
                } // FILE_ATTRIBUTE_REPARSE_POINT
            }
            if meta.is_symlink() || !(meta.is_dir() || meta.is_file()) {
                return false;
            }
        }
    }
    true
}

struct Import {
    name: String,
    paths: Vec<PathBuf>,
    skipped: usize,
}

fn parse(text: &str, source: &Path, scope: Scope) -> Result<Import> {
    ensure!(text.len() <= MAX_BYTES, "Плейлист больше 2 МиБ");
    let base = source.parent().context("Нет каталога плейлиста")?;
    let name = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("M3U")
        .chars()
        .take(80)
        .collect();
    let mut import = Import {
        name,
        paths: vec![],
        skipped: 0,
    };
    for (n, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        ensure!(
            n < MAX_TRACKS * 3 && line.len() <= MAX_PATH,
            "Слишком длинный плейлист"
        );
        let entry = line.trim();
        ensure!(
            !entry.starts_with("#EXT-X-"),
            "Потоковые плейлисты HLS не поддерживаются"
        );
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        match resolve(base, entry, scope) {
            Some(path) => {
                ensure!(
                    import.paths.len() < MAX_TRACKS,
                    "Лимит: {MAX_TRACKS} треков"
                );
                import.paths.push(path);
            }
            None => import.skipped += 1,
        }
    }
    ensure!(
        !import.paths.is_empty(),
        "В плейлисте нет локальных аудиотреков"
    );
    Ok(import)
}

fn import(source: &Path, scope: Scope) -> Result<Import> {
    let source = std::path::absolute(source)?;
    ensure!(
        router::is_playlist(&source) && plain_local(&source),
        "Выберите локальный файл M3U или M3U8"
    );
    let version = FileVersion::read(&source)?;
    let mut text = String::new();
    fs::File::open(&source)?
        .take((MAX_BYTES + 1) as u64)
        .read_to_string(&mut text)
        .context("Требуется плейлист в UTF-8")?;
    version.verify(&source)?;
    parse(&text, &source, scope)
}

fn export(list: &Playlist, target: &Path, scope: Scope) -> Result<()> {
    ensure!(
        router::is_playlist(target)
            && local_path(target)
            && target.parent().is_some_and(plain_local),
        "Выберите новый локальный файл M3U или M3U8"
    );
    let mut text = String::from("#EXTM3U\n");
    for track in &list.tracks {
        ensure!(scope.allows(&track.path), "Некорректный путь");
        text.push_str(router::media_path_text(&track.path)?);
        text.push('\n');
    }
    ensure!(text.len() <= MAX_BYTES, "Плейлист больше 2 МиБ");
    StagedFile::bytes(target, text.as_bytes())?
        .publish_new(target)
        .context("Не удалось сохранить плейлист. Выберите новое имя")?;
    Ok(())
}

fn folder(path: &Path, scope: Scope) -> Result<Vec<PathBuf>> {
    ensure!(plain_local(path), "Выберите локальную папку без ссылок");
    let mut tracks = Vec::new();
    for (n, entry) in fs::read_dir(path)?.enumerate() {
        ensure!(
            n < 65_536,
            "Слишком большая папка. Выберите отдельные файлы"
        );
        let entry = entry?;
        if entry.file_type()?.is_file() && scope.allows(&entry.path()) {
            ensure!(tracks.len() < MAX_TRACKS, "Слишком много треков");
            tracks.push(entry.path());
        }
    }
    tracks.sort_by(|a, b| {
        router::natural_cmp(
            &a.to_string_lossy().to_lowercase(),
            &b.to_string_lossy().to_lowercase(),
        )
    });
    ensure!(!tracks.is_empty(), "В папке нет локальных аудиотреков");
    Ok(tracks)
}

struct Session {
    scope: Scope,
    available: HashSet<i32>,
    store: Store<Library>,
    library: Library,
    preview: Option<Import>,
}

type Selection = (Vec<PathBuf>, usize);

fn queue(list: &Playlist, id: i32) -> Result<Selection> {
    let mut index = None;
    let mut paths = Vec::new();
    for track in &list.tracks {
        if plain_local(&track.path) && track.path.is_file() {
            if track.id == id {
                index = Some(paths.len());
            }
            paths.push(track.path.clone());
        }
    }
    ensure!(
        !paths.is_empty(),
        "Треки недоступны. Проверьте расположение файлов"
    );
    let start = if id == 0 {
        0
    } else {
        index.context("Трек недоступен. Проверьте расположение файла")?
    };
    Ok((paths, start))
}

impl Session {
    fn load(scope: Scope) -> Result<Self> {
        let (store, library, error) = match scope {
            Scope::Audio => Store::<Library>::playlists(),
            Scope::Mixed => Store::<Library>::media_lists(),
        };
        if let Some(message) = error {
            bail!(message);
        }
        library
            .validate(scope)
            .context("Проверьте playlists.json. Запись отключена")?;
        Ok(Self {
            scope,
            available: HashSet::new(),
            store,
            library,
            preview: None,
        })
    }

    fn perform(&mut self, op: &str, id: i32, arg: &str) -> Result<(String, Option<Selection>)> {
        let current = || {
            self.library
                .current()
                .map(|idx| &self.library.lists[idx])
                .context("Выберите плейлист")
        };
        let formats = [("Плейлист", router::PLAYLIST_EXTS)];
        let mut next = self.library.clone();
        let mut message = String::new();
        match op {
            "open" | "cancel" => {
                self.preview = None;
                return Ok((message, None));
            }
            "refresh" => return Ok((message, None)),
            "import" | "external" => {
                let source = if op == "external" {
                    PathBuf::from(arg)
                } else if let Some(path) = dialog::pick_file("Импорт M3U", &formats) {
                    path
                } else {
                    return Ok((message, None));
                };
                let preview = import(&source, self.scope)?;
                message = format!(
                    "Локальных аудиотреков: {}. Пропущено: {}. Сохраните, чтобы добавить плейлист.",
                    preview.paths.len(),
                    preview.skipped
                );
                self.preview = Some(preview);
                return Ok((message, None));
            }
            "save-import" => {
                let preview = self.preview.as_ref().context("Выберите файл")?;
                next.create(arg)?;
                next.add(preview.paths.iter().cloned())?;
            }
            "select" => {
                let item = self
                    .library
                    .lists
                    .get(id as usize)
                    .context("Плейлист не найден")?;
                self.library.active = Some(item.id);
                return Ok((message, None));
            }
            "new" => next.create(arg)?,
            "files" => {
                let mut all_media = Vec::new();
                if self.scope == Scope::Mixed {
                    all_media.extend_from_slice(router::IMAGE_EXTS);
                    all_media.extend_from_slice(&["zip", "cbz"]);
                    all_media.extend_from_slice(router::AUDIO_EXTS);
                    all_media.extend_from_slice(router::VIDEO_EXTS);
                }
                let paths = dialog::pick_files(
                    "Добавить аудиофайлы",
                    &match self.scope {
                        Scope::Audio => vec![("Аудио", router::AUDIO_EXTS)],
                        Scope::Mixed => vec![
                            ("Media", all_media.as_slice()),
                            ("Images", router::IMAGE_EXTS),
                            ("Archives", &["zip", "cbz"]),
                            ("Audio", router::AUDIO_EXTS),
                            ("Video", router::VIDEO_EXTS),
                        ],
                    },
                );
                if paths.is_empty() {
                    return Ok((message, None));
                }
                ensure!(
                    paths.iter().all(|p| self.scope.allows(p)),
                    "Выберите только локальные аудиофайлы"
                );
                next.add(paths)?;
            }
            "folder" => {
                let Some(dir) = dialog::pick_dir("Добавить треки из папки")
                else {
                    return Ok((message, None));
                };
                next.add(folder(&dir, self.scope)?)?;
            }
            "export" => {
                let list = current()?;
                if let Some(mut target) =
                    dialog::save_file("Экспорт в новый файл", &formats, "playlist.m3u8")
                {
                    if target.extension().is_none() {
                        target.set_extension("m3u8");
                    }
                    export(list, &target, self.scope)?;
                    message = "Плейлист экспортирован".into();
                }
                return Ok((message, None));
            }
            "play" => return Ok((message, Some(queue(current()?, id)?))),
            _ => next.edit(op, id, arg)?,
        }
        next.validate(self.scope)?;
        self.store
            .save(&next)
            .context("Не удалось сохранить плейлист. Проверьте размер и изменения в другом окне")?;
        self.library = next;
        self.preview = None;
        Ok(("Изменения сохранены".into(), None))
    }

    fn refresh_availability(&mut self) {
        self.available.clear();
        if let Some(index) = self.library.current() {
            for track in &self.library.lists[index].tracks {
                if plain_local(&track.path) && track.path.is_file() {
                    self.available.insert(track.id);
                }
            }
        }
    }
    fn project(&self, ui: &MainWindow) {
        let view = ui.global::<SavedLists>();
        view.set_scope(self.scope.index() as i32);
        view.set_can_open(!self.available.is_empty());
        let active = self.library.current();
        view.set_names(
            Rc::new(VecModel::from(
                self.library
                    .lists
                    .iter()
                    .map(|l| SharedString::from(l.name.as_str()))
                    .collect::<Vec<_>>(),
            ))
            .into(),
        );
        view.set_current(active.map_or(-1, |idx| idx as i32));
        view.set_preview_name(
            self.preview
                .as_ref()
                .map(|p| p.name.as_str())
                .unwrap_or_default()
                .into(),
        );
        self.filter(ui);
    }

    fn filter(&self, ui: &MainWindow) {
        let view = ui.global::<SavedLists>();
        let needle = view.get_filter().trim().to_lowercase();
        let mut rows = vec![];
        if let Some(idx) = self.library.current() {
            for (pos, track) in self.library.lists[idx].tracks.iter().enumerate() {
                let path = track.path.to_string_lossy();
                if needle.is_empty() || path.to_lowercase().contains(&needle) {
                    rows.push(PlaylistEntry {
                        key: track.id,
                        available: self.available.contains(&track.id),
                        kind: match router::classify_extension(&track.path) {
                            Some(MediaKind::Image) => 0,
                            Some(MediaKind::Audio) => 1,
                            Some(MediaKind::Video) => 2,
                            None => -1,
                        },
                        title: format!(
                            "{} · {}",
                            pos + 1,
                            track.path.file_name().unwrap_or_default().to_string_lossy()
                        )
                        .into(),
                        folder: track
                            .path
                            .parent()
                            .unwrap_or(Path::new(""))
                            .to_string_lossy()
                            .as_ref()
                            .into(),
                    });
                }
            }
        }
        view.set_entries(Rc::new(VecModel::from(rows)).into());
    }
}

pub fn open(ui: &MainWindow, path: &Path) {
    match router::media_path_text(path) {
        Ok(s) => ui
            .global::<SavedLists>()
            .invoke_action("external".into(), 0, s.into()),
        Err(err) => ui.set_status_text(err.to_string().into()),
    }
}

pub fn install(ui: &MainWindow, play: Rc<dyn Fn(Vec<PathBuf>, usize)>) {
    let state: Rc<RefCell<[Option<Session>; 2]>> = Rc::default();
    let weak = ui.as_weak();
    let poll = Rc::new(Timer::default());
    ui.global::<SavedLists>().on_action(move |op, id, arg| {
        let Some(ui) = weak.upgrade() else { return };
        let view = ui.global::<SavedLists>();
        if op == "search" {
            if let Some(s) = &state.borrow()[Scope::from_index(view.get_scope()).index()] {
                s.filter(&ui);
            }
            return;
        }
        if view.get_busy() || (op == "scope" && !matches!(id, 0 | 1)) {
            return;
        }
        if matches!(op.as_str(), "open" | "open-media" | "external") {
            if ui.get_transport_blocked() && !view.get_opened() {
                return;
            }
            view.set_filter("".into());
            view.set_opened(true);
        }
        view.set_status("".into());
        view.set_busy(true);
        let scope = match op.as_str() {
            "open" | "external" => Scope::Audio,
            "open-media" => Scope::Mixed,
            "scope" => Scope::from_index(id),
            _ => Scope::from_index(view.get_scope()),
        };
        let mut session = state.borrow_mut()[scope.index()].take();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (cmd, value) = (
            if matches!(op.as_str(), "scope" | "open-media") {
                "open".to_string()
            } else {
                op.to_string()
            },
            arg.to_string(),
        );
        let job = std::thread::Builder::new()
            .name("playlists".into())
            .spawn(move || {
                let result = (|| {
                    if session.is_none() {
                        session = Some(Session::load(scope)?);
                    }
                    let result = session
                        .as_mut()
                        .context("Не удалось открыть плейлисты")?
                        .perform(&cmd, id, &value);
                    if let Some(session) = session.as_mut() {
                        session.refresh_availability();
                    }
                    result
                })();
                let _ = tx.send((session, result));
            });
        if job.is_err() {
            view.set_busy(false);
            view.set_status("Не удалось запустить обработку плейлистов".into());
            return;
        }
        let state = state.clone();
        let window = weak.clone();
        let timer = Rc::downgrade(&poll);
        let play = play.clone();
        poll.start(TimerMode::Repeated, Duration::from_millis(24), move || {
            let reply = match rx.try_recv() {
                Ok(reply) => reply,
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(_) => (None, Err(anyhow::anyhow!("Обработка плейлистов прервана"))),
            };
            if let Some(timer) = timer.upgrade() {
                timer.stop();
            }
            let Some(ui) = window.upgrade() else { return };
            let view = ui.global::<SavedLists>();
            let (session, result) = reply;
            if result.is_ok() {
                view.set_form("".into());
                if matches!(
                    op.as_str(),
                    "select"
                        | "new"
                        | "delete"
                        | "save-import"
                        | "open"
                        | "open-media"
                        | "scope"
                        | "external"
                ) {
                    view.set_filter("".into());
                }
            }
            if let Some(s) = session.as_ref()
                && (result.is_ok() || Scope::from_index(view.get_scope()) == scope)
            {
                s.project(&ui);
            }
            state.borrow_mut()[scope.index()] = session;
            view.set_busy(false);
            match result {
                Ok((_, Some((queue, index)))) => {
                    view.set_opened(false);
                    play(queue, index);
                }
                Ok((message, None)) => view.set_status(message.into()),
                Err(err) => view.set_status(err.to_string().into()),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::test_dir;

    #[test]
    fn mixed_list_preserves_missing_duplicate_occurrences_and_scope() {
        let dir = test_dir();
        let image = dir.join("a.png");
        let video = dir.join("b.mp4");
        let audio = dir.join("c.flac");
        let missing = dir.join("missing.cbz");
        for p in [&image, &video, &audio] {
            fs::write(p, b"fixture").unwrap();
        }
        let mut library = Library::default();
        library.create("Mixed").unwrap();
        library
            .add([
                missing.clone(),
                image.clone(),
                video.clone(),
                audio.clone(),
                image.clone(),
            ])
            .unwrap();
        assert!(library.validate(Scope::Audio).is_err());
        library.validate(Scope::Mixed).unwrap();
        let list = &library.lists[0];
        let last = list.tracks[4].id;
        assert_eq!(
            queue(list, last).unwrap(),
            (
                vec![image.clone(), video.clone(), audio.clone(), image.clone()],
                3
            )
        );
        assert!(queue(list, list.tracks[0].id).is_err());
        let target = dir.join("mixed.m3u8");
        export(list, &target, Scope::Mixed).unwrap();
        assert_eq!(
            import(&target, Scope::Mixed).unwrap().paths,
            [missing, image.clone(), video, audio.clone(), image]
        );
        assert_eq!(import(&target, Scope::Audio).unwrap().paths, [audio]);
        library.edit("clear", 0, "").unwrap();
        assert!(library.lists[0].tracks.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bounded_interchange_resolves_relative_unicode_and_skips_remote_or_non_audio() {
        let dir = test_dir();
        let path = dir.join("lists/поездка.m3u8");
        let text = concat!(
            "\u{feff}#EXTM3U\r\n#EXTINF:42,Artist\r\n..\\диск\\Б.flac\r\n",
            "https://example.invalid/a.mp3\nfile:///a.mp3\n\\\\server\\media\\a.mp3\n//host/media/a.mp3\n",
            "music:bad.mp3\nphoto.jpg\nvideo.mp4\nnext.m3u8\nNUL.mp3\n",
            "../диск/Б.flac\nmissing.wav\n"
        );
        let parsed = parse(text, &path, Scope::Audio).unwrap();
        assert_eq!(parsed.skipped, 9);
        let track = dir.join("диск/Б.flac");
        assert_eq!(
            parsed.paths,
            [track.clone(), track, dir.join("lists/missing.wav")]
        );
        assert!(parse("#EXT-X-TARGETDURATION:5\nsong.mp3", &path, Scope::Audio).is_err());
        assert!(parse(&"A".repeat(MAX_PATH + 1), &path, Scope::Audio).is_err());
        assert!(parse(&"song.wav\n".repeat(MAX_TRACKS + 1), &path, Scope::Audio).is_err());
        assert!(parse(&"#\n".repeat(MAX_BYTES / 2 + 1), &path, Scope::Audio).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identity_round_trip_missing_tracks_and_exclusive_publication() {
        let dir = test_dir();
        let song = dir.join("дубль.flac");
        fs::write(&song, b"source").unwrap();
        let mut library = Library::default();
        library.create("First").unwrap();
        let first = library.active;
        library.create("Second").unwrap();
        let active = library.active;
        library.edit("rename", 0, "Музыка").unwrap();
        library
            .add([dir.join("missing.mp3"), song.clone(), song.clone()])
            .unwrap();
        library.validate(Scope::Audio).unwrap();
        let id = library.lists[1].tracks[2].id;
        assert_eq!(queue(&library.lists[1], id).unwrap().1, 1);
        assert!(queue(&library.lists[1], library.lists[1].tracks[0].id).is_err());
        library.edit("up", id, "").unwrap();
        assert_eq!(queue(&library.lists[1], id).unwrap().1, 0);
        library.edit("down", id, "").unwrap();
        library.active = first;
        library.edit("delete", 0, "").unwrap();
        assert_eq!(library.active, active);
        library.validate(Scope::Audio).unwrap();
        let restored: Library =
            serde_json::from_slice(&serde_json::to_vec(&library).unwrap()).unwrap();
        assert_eq!(restored, library);
        let list = &restored.lists[0];
        let target = dir.join("Проверка.m3u8");
        export(list, &target, Scope::Audio).unwrap();
        let imported = import(&target, Scope::Audio).unwrap();
        assert_eq!(
            imported.paths,
            [dir.join("missing.mp3"), song.clone(), song.clone()]
        );
        let snapshot = fs::read(&target).unwrap();
        library.edit("remove", id, "").unwrap();
        assert_eq!(library.lists[0].tracks.len(), 2);
        assert!(export(&library.lists[0], &target, Scope::Audio).is_err());
        assert_eq!(fs::read(&target).unwrap(), snapshot);
        assert_eq!(fs::read(&song).unwrap(), b"source");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_invalid_ids_names_and_redirects() {
        let mut library = Library::default();
        library.create("Name").unwrap();
        library.create("name").unwrap();
        assert!(library.validate(Scope::Audio).is_err());
        library.edit("rename", 0, "Other").unwrap();
        library.validate(Scope::Audio).unwrap();
        library.lists[1].id = library.lists[0].id;
        assert!(library.validate(Scope::Audio).is_err());
        #[cfg(unix)]
        {
            let dir = test_dir();
            std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
            assert!(!plain_local(&dir.join("loop")));
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
