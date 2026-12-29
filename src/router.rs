//! Роутер медиа: определение типа файла, смешанный плейлист и навигация.
//!
//! По расширению (плюс magic bytes для неизвестных расширений) файл
//! классифицируется как Image/Audio/Video. При открытии файла автоматически
//! сканируется родительская директория на все поддерживаемые медиафайлы
//! (натуральная сортировка) и формируется смешанный плейлист — Next/Prev
//! переключают между картинками и треками одной папки.
//!
//! Изображения и symphonia-аудио не требуют FFmpeg: при переключении между
//! ними FFmpeg НЕ инициализируется (инвариант AGENT.md №2). Video пока
//! заглушка до этапа видео.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Тип медиафайла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Audio,
    Video,
}

pub(crate) const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "bmp", "webp", "qoi", "ppm", "pgm", "pam", "pfm", "jxl",
    "hdr", "ff", "farbfeld",
];
pub(crate) const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "opus", "wav", "m4a", "aac", "aif", "aiff", "alac", "caf", "ac3",
    "eac3", "wma", "mp2",
];
pub(crate) const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "avi", "mov", "ts", "m2ts", "flv", "wmv", "mpg", "mpeg", "m4v", "ogv",
    "3gp", "vob",
];

/// A lossy label must never become the path for a subsequent file action.
pub fn media_path_text(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("Путь к файлу содержит недопустимые символы Unicode"))
}

/// Классификация файла: по расширению, для неизвестных расширений — magic
/// bytes. `None` — файл не похож ни на один поддерживаемый медиаформат.
pub fn classify(path: &Path) -> Option<MediaKind> {
    if let Some(ext) = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
    {
        if IMAGE_EXTS.contains(&ext.as_str()) {
            return Some(MediaKind::Image);
        }
        if AUDIO_EXTS.contains(&ext.as_str()) {
            return Some(MediaKind::Audio);
        }
        if VIDEO_EXTS.contains(&ext.as_str()) {
            return Some(MediaKind::Video);
        }
    }
    sniff_magic(path)
}

/// Определение типа по magic bytes (для файлов без известного расширения).
fn sniff_magic(path: &Path) -> Option<MediaKind> {
    use std::io::Read;
    let mut magic = [0u8; 16];
    let read = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut magic))
        .ok()?;
    let m = &magic[..read];

    let starts = |prefix: &[u8]| m.starts_with(prefix);
    // RIFF-контейнеры: подтип по смещению 8.
    let riff_kind = if starts(b"RIFF") && m.len() >= 12 {
        match &m[8..12] {
            b"WAVE" => Some(MediaKind::Audio),
            b"WEBP" => Some(MediaKind::Image),
            b"AVI " => Some(MediaKind::Video),
            _ => None,
        }
    } else {
        None
    };

    riff_kind.or_else(|| {
        if starts(b"fLaC")
            || starts(b"OggS")
            || starts(b"ID3")
            // Синхронизация MPEG-аудио: 0xFF E0/Fx (11 младших бит = 1).
            || (m.len() >= 2 && m[0] == 0xFF && m[1] & 0xE0 == 0xE0)
        {
            Some(MediaKind::Audio)
        } else if starts(b"\x89PNG") || starts(b"\xFF\xD8\xFF") || starts(b"GIF8") || starts(b"BM")
        {
            Some(MediaKind::Image)
        } else if m.len() >= 8 && &m[4..8] == b"ftyp" {
            // ISO MP4: без расширения считаем видео (m4a уточняется по нему).
            Some(MediaKind::Video)
        } else {
            None
        }
    })
}

/// Элемент смешанного плейлиста.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFile {
    pub path: PathBuf,
    pub kind: MediaKind,
}

/// Скан родительской директории `path` на поддерживаемые медиафайлы,
/// натуральная сортировка по имени (img2 < img10).
pub fn scan_playlist(path: &Path) -> Vec<MediaFile> {
    let t0 = std::time::Instant::now();
    let parent = path.parent().unwrap_or(Path::new("."));
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let mut items = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            // Keep bare file names bare so the original selection still matches.
            let p = parent.join(entry.file_name());
            if p.to_str().is_none() || !p.is_file() {
                continue;
            }
            if let Some(kind) = classify(&p) {
                items.push(MediaFile { path: p, kind });
            }
        }
    }
    items.sort_by(|a, b| {
        let an = a
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        let bn = b
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        natural_cmp(&an, &bn).then_with(|| a.path.cmp(&b.path))
    });
    // Метка профилировщика старта (скан выполняется в фоновом потоке —
    // см. spawn_playlist_scan в main.rs).
    crate::prof::mark_once("playlist: скан родительской папки");
    tracing::debug!(
        target: "app",
        items = items.len(),
        elapsed_ms = t0.elapsed().as_millis() as u64,
        dir = %dir.display(),
        "скан плейлиста завершён"
    );
    items
}

/// Натуральное сравнение строк: последовательные цифры сравниваются как
/// числа (по длине значащей части, затем лексикографически), остальное —
/// побайтово (UTF-8 сохраняет порядок кодовых точек).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (da, db) = (
            a.as_bytes()[i].is_ascii_digit(),
            b.as_bytes()[j].is_ascii_digit(),
        );
        match (da, db) {
            (true, true) => {
                // Число: пропускаем ведущие нули, сравниваем значащие части.
                let s0 = i;
                while i < a.len() && a.as_bytes()[i].is_ascii_digit() {
                    i += 1;
                }
                let t0 = j;
                while j < b.len() && b.as_bytes()[j].is_ascii_digit() {
                    j += 1;
                }
                let na = &a.as_bytes()[s0..i];
                let nb = &b.as_bytes()[t0..j];
                let sa = na.iter().position(|&c| c != b'0').unwrap_or(na.len());
                let sb = nb.iter().position(|&c| c != b'0').unwrap_or(nb.len());
                let (ma, mb) = (&na[sa..], &nb[sb..]);
                let ord = ma.len().cmp(&mb.len()).then_with(|| ma.cmp(mb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            _ => {
                let ord = a.as_bytes()[i].cmp(&b.as_bytes()[j]);
                if ord != Ordering::Equal {
                    return ord;
                }
                i += 1;
                j += 1;
            }
        }
    }
    // Хвост: более длинная строка больше.
    (a.len() - i).cmp(&(b.len() - j))
}

/// Режим повтора плейлиста: Без повтора → Повтор трека → Повтор списка.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    Track,
    All,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Track,
            Self::Track => Self::All,
            Self::All => Self::Off,
        }
    }

    #[allow(dead_code)]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "Без повтора",
            Self::Track => "Повтор трека",
            Self::All => "Повтор списка",
        }
    }
}

/// Смешанный плейлист с курсором текущего файла, поддержкой повтора и перемешивания.
#[derive(Debug, Default, Clone)]
pub struct Playlist {
    items: Vec<MediaFile>,
    index: usize,
    repeat_mode: RepeatMode,
    shuffle: bool,
    shuffle_order: Vec<usize>,
    shuffle_pos: usize,
    /// Семя для детерминированного генератора случайных чисел перемешивания.
    rng_state: u64,
}

impl Playlist {
    /// Построить плейлист вокруг открытого файла: скан родительской
    /// директории, курсор на открытый файл (он остаётся текущим, даже если
    /// появился в скане позже позиции сортировки).
    pub fn new_around(path: &Path) -> Self {
        let items = scan_playlist(path);
        let index = items
            .iter()
            .position(|m| m.path == path)
            .unwrap_or_default();
        Self {
            items,
            index,
            ..Self::default()
        }
    }

    /// The opener scans on each track change. Keep the same permutation and
    /// history for surviving paths, appending newly discovered items once.
    pub fn inherit_playback(&mut self, old: &Self) {
        self.repeat_mode = old.repeat_mode;
        self.rng_state = old.rng_state;
        self.shuffle = old.shuffle;
        if !self.shuffle {
            return;
        }
        if self.current() != old.current() {
            self.rebuild_shuffle();
            return;
        }
        if self.items == old.items {
            self.shuffle_order.clone_from(&old.shuffle_order);
            self.shuffle_pos = old.shuffle_pos;
            return;
        }
        let mut indices: std::collections::HashMap<_, _> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, file)| (&file.path, i))
            .collect();
        self.shuffle_order = old
            .shuffle_order
            .iter()
            .filter_map(|&i| indices.remove(&old.items[i].path))
            .collect();
        self.shuffle_order.extend(
            self.items
                .iter()
                .enumerate()
                .filter_map(|(i, file)| indices.contains_key(&file.path).then_some(i)),
        );
        self.sync_shuffle_pos();
    }

    fn sync_shuffle_pos(&mut self) {
        if self.shuffle {
            self.shuffle_pos = self
                .shuffle_order
                .iter()
                .position(|&i| i == self.index)
                .unwrap_or_default();
        }
    }

    /// Простой и быстрый PRNG (xorshift64) без внешних зависимостей.
    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng_state;
        if x == 0 {
            x = 0x853c49e6748fea9b;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    /// Пересобрать случайный порядок воспроизведения (текущий трек первым).
    pub fn rebuild_shuffle(&mut self) {
        let n = self.items.len();
        if n == 0 {
            self.shuffle_order.clear();
            self.shuffle_pos = 0;
            return;
        }

        let mut order: Vec<usize> = (0..n).collect();
        // Текущий трек на первой позиции
        if let Some(pos) = order.iter().position(|&idx| idx == self.index) {
            order.swap(0, pos);
        }

        // Fisher-Yates перемешивание оставшихся треков
        for i in (2..n).rev() {
            let j = 1 + (self.next_rand() as usize % i);
            order.swap(i, j);
        }

        self.shuffle_order = order;
        self.shuffle_pos = 0;
    }

    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    pub fn set_shuffle(&mut self, shuffle: bool) {
        if self.shuffle != shuffle {
            self.shuffle = shuffle;
            if shuffle {
                self.rebuild_shuffle();
            }
        }
    }

    pub fn is_shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Пуст ли плейлист.
    #[allow(dead_code)] // используется в тестах и будущих этапах
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Текущий файл.
    pub fn current(&self) -> Option<&MediaFile> {
        self.items.get(self.index)
    }

    pub fn next(&mut self) -> Option<&MediaFile> {
        self.step(1, false, true)
    }

    pub fn prev(&mut self) -> Option<&MediaFile> {
        self.step(-1, false, true)
    }

    pub fn step_audio(&mut self, dir: isize) -> Option<&MediaFile> {
        self.step(dir, true, true)
    }

    /// Search without moving either cursor until a match is found. Wrapping
    /// the same permutation makes Previous retrace Next across the boundary.
    fn step(&mut self, dir: isize, audio_only: bool, wrap: bool) -> Option<&MediaFile> {
        let n = self.items.len();
        let mut pos = if self.shuffle {
            self.shuffle_pos
        } else {
            self.index
        };
        for _ in 0..n {
            if dir < 0 {
                pos = if pos == 0 { n - 1 } else { pos - 1 };
            } else {
                pos += 1;
                if pos == n {
                    if !wrap {
                        return None;
                    }
                    pos = 0;
                }
            }
            let idx = if self.shuffle {
                self.shuffle_order[pos]
            } else {
                pos
            };
            if !audio_only || self.items[idx].kind == MediaKind::Audio {
                self.index = idx;
                self.shuffle_pos = pos;
                return self.current();
            }
        }
        None
    }

    pub fn on_track_ended(&mut self) -> Option<&MediaFile> {
        let audio_only = self.current()?.kind == MediaKind::Audio;
        match self.repeat_mode {
            RepeatMode::Track => self.current(),
            RepeatMode::All => self.step(1, audio_only, true),
            RepeatMode::Off => self.step(1, audio_only, false),
        }
    }

    /// Позиция файла в плейлисте (0 — не найден).
    pub fn index_of(&self, path: &Path) -> Option<usize> {
        self.items.iter().position(|m| m.path == path)
    }

    /// Ordered, non-wrapping subset for prefetch. During an asynchronous
    /// playlist replacement the displayed file can differ from the cursor.
    pub fn image_window(&self, path: &Path, radius: usize) -> Vec<PathBuf> {
        let Some(center) = self
            .current()
            .is_some_and(|item| item.path == path)
            .then_some(self.index)
            .or_else(|| self.index_of(path))
        else {
            return Vec::new();
        };
        let image = |item: &MediaFile| (item.kind == MediaKind::Image).then(|| item.path.clone());
        let mut paths: Vec<_> = self.items[..center]
            .iter()
            .rev()
            .filter_map(image)
            .take(radius)
            .collect();
        paths.reverse();
        paths.push(path.to_owned());
        paths.extend(
            self.items[center + 1..]
                .iter()
                .filter_map(image)
                .take(radius),
        );
        paths
    }

    /// Все элементы плейлиста (лента миниатюр).
    pub fn items(&self) -> &[MediaFile] {
        &self.items
    }

    /// Прыжок курсора к файлу (клик по миниатюре ленты). Возвращает true,
    /// если файл найден.
    pub fn jump_to(&mut self, path: &Path) -> bool {
        match self.index_of(path) {
            Some(pos) => {
                if self.shuffle && pos != self.index {
                    // A direct selection follows the current track in history.
                    let Some(old_pos) = self.shuffle_order.iter().position(|&i| i == pos) else {
                        return false;
                    };
                    self.shuffle_order.remove(old_pos);
                    if old_pos > self.shuffle_pos {
                        self.shuffle_pos += 1;
                    }
                    self.shuffle_order.insert(self.shuffle_pos, pos);
                }
                self.index = pos;
                true
            }
            None => false,
        }
    }

    /// Соседний файл `kind` по кругу с шагом `dir` (+1/-1): пропускает
    /// элементы другого типа (режим фото листает только изображения).
    /// None — других файлов `kind` в плейлисте нет.
    pub fn step_kind(&mut self, dir: isize, kind: MediaKind) -> Option<&MediaFile> {
        let n = self.items.len();
        if n == 0 {
            return None;
        }
        let step = if dir >= 0 { 1 } else { n - 1 };
        for i in 1..=n {
            let idx = (self.index + step * i) % n;
            if self.items[idx].kind == kind {
                self.index = idx;
                self.sync_shuffle_pos();
                return self.current();
            }
        }
        None
    }

    /// Удалить файл из плейлиста (корзина/потеря файла). Курсор остаётся на
    /// той же позиции (следующий элемент сдвигается на место удалённого);
    /// для последнего элемента — на новый последний. Возвращает элемент,
    /// ставший текущим.
    pub fn remove(&mut self, path: &Path) -> Option<&MediaFile> {
        let pos = self.index_of(path)?;
        self.items.remove(pos);
        if pos < self.index || self.index >= self.items.len() {
            self.index = self.index.saturating_sub(1);
        }
        if self.shuffle {
            self.shuffle_order.retain_mut(|idx| {
                if *idx == pos {
                    return false;
                }
                if *idx > pos {
                    *idx -= 1;
                }
                true
            });
            self.sync_shuffle_pos();
        }
        self.current()
    }

    /// Переименование файла на диске: обновить путь в плейлисте. Курсор
    /// следует за переименованным элементом. Возвращает true, если файл
    /// был найден.
    pub fn replace_path(&mut self, old: &Path, new: PathBuf) -> bool {
        if let Some(pos) = self.index_of(old) {
            if self.items[pos].path != new {
                self.items[pos].path = new;
            }
            true
        } else {
            false
        }
    }

    /// Индекс текущего элемента (для ленты миниатюр).
    pub fn position(&self) -> usize {
        self.index
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_cmp_numbers() {
        assert_eq!(natural_cmp("img2.png", "img10.png"), Ordering::Less);
        assert_eq!(natural_cmp("img10.png", "img9.png"), Ordering::Greater);
        assert_eq!(natural_cmp("img002.png", "img2.png"), Ordering::Equal);
        assert_eq!(natural_cmp("track 1.flac", "track 2.flac"), Ordering::Less);
        assert_eq!(natural_cmp("a1b1", "a1b2"), Ordering::Less);
        assert_eq!(natural_cmp("abc", "abd"), Ordering::Less);
        assert_eq!(natural_cmp("", ""), Ordering::Equal);
        assert_eq!(natural_cmp("ab", "abc"), Ordering::Less);
        // Многозначные числа без переполнения.
        assert_eq!(
            natural_cmp("99999999999999999999", "100000000000000000000"),
            Ordering::Less
        );
    }

    #[test]
    fn classify_by_extension() {
        assert_eq!(classify(Path::new("a/b.png")), Some(MediaKind::Image));
        assert_eq!(classify(Path::new("A/B.JPG")), Some(MediaKind::Image));
        assert_eq!(classify(Path::new("x/y.FLAC")), Some(MediaKind::Audio));
        assert_eq!(classify(Path::new("x/y.m4a")), Some(MediaKind::Audio));
        assert_eq!(classify(Path::new("x/y.OGG")), Some(MediaKind::Audio));
        assert_eq!(classify(Path::new("x/y.mkv")), Some(MediaKind::Video));
        assert_eq!(classify(Path::new("x/y.txt")), None);
        for ext in ["jxl", "pfm", "farbfeld", "JPE", "jfif"] {
            assert_eq!(
                classify(Path::new(&format!("x/y.{ext}"))),
                Some(MediaKind::Image)
            );
        }
        for ext in ["pbm", "tga"] {
            assert!(!IMAGE_EXTS.contains(&ext));
        }
    }

    #[test]
    fn classify_by_magic() {
        let dir = std::env::temp_dir().join("koma-test-router");
        std::fs::create_dir_all(&dir).unwrap();

        let cases: &[(&str, &[u8], MediaKind)] = &[
            ("noext_flac", b"fLaC\x00\x00", MediaKind::Audio),
            ("noext_ogg", b"OggS\x00\x02", MediaKind::Audio),
            ("noext_id3", b"ID3\x04\x00", MediaKind::Audio),
            ("noext_mp3sync", &[0xFF, 0xFB, 0x90, 0x00], MediaKind::Audio),
            ("noext_wav", b"RIFF\x04\x00\x00\x00WAVE", MediaKind::Audio),
            (
                "noext_webp",
                b"RIFF\x04\x00\x00\x00WEBPVP8 ",
                MediaKind::Image,
            ),
            ("noext_png", b"\x89PNG\r\n\x1a\n", MediaKind::Image),
            ("noext_jpg", b"\xFF\xD8\xFF\xE0", MediaKind::Image),
            ("noext_gif", b"GIF89a", MediaKind::Image),
            ("noext_mp4", b"\x00\x00\x00\x18ftypisom", MediaKind::Video),
        ];
        for (name, bytes, kind) in cases {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(classify(&p), Some(*kind), "файл {name}");
        }
        // Неизвестные байты — None.
        let p = dir.join("noext_unknown");
        std::fs::write(&p, b"hello world this is text").unwrap();
        assert_eq!(classify(&p), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn image_window_skips_other_media_and_handles_a_stale_cursor() {
        let playlist = Playlist {
            items: (0..10_000)
                .map(|i| MediaFile {
                    path: PathBuf::from(i.to_string()),
                    kind: if i % 2 == 0 {
                        MediaKind::Image
                    } else {
                        MediaKind::Audio
                    },
                })
                .collect(),
            index: 5000,
            ..Default::default()
        };
        let window = |p: &str| playlist.image_window(Path::new(p), 2);
        assert_eq!(
            window("5000"),
            ["4996", "4998", "5000", "5002", "5004"].map(PathBuf::from)
        );
        assert_eq!(window("0"), ["0", "2", "4"].map(PathBuf::from));
        assert_eq!(window("9998"), ["9994", "9996", "9998"].map(PathBuf::from));
        assert!(window("gone").is_empty());
    }

    #[test]
    #[cfg(any(windows, unix))]
    fn invalid_native_name_cannot_alias_a_unicode_path() {
        #[cfg(unix)]
        let invalid = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(b"\xff.png").to_owned()
        };
        #[cfg(windows)]
        let invalid = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0xd800, 46, 112, 110, 103])
        };
        let path = PathBuf::from(invalid);
        assert!(media_path_text(&path).is_err());
        let alias = path.to_string_lossy();
        assert_eq!(media_path_text(Path::new(alias.as_ref())).unwrap(), "�.png");
    }

    #[test]
    fn playlist_navigation_wraps() {
        let dir = std::env::temp_dir().join("koma-test-playlist");
        std::fs::create_dir_all(&dir).unwrap();
        let names = ["10.mp3", "2.png", "1.jpg"];
        for n in names {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let opened = dir.join("2.png");
        let mut pl = Playlist::new_around(&opened);
        assert_eq!(pl.len(), 3);
        // Натуральный порядок: 1.jpg, 2.png, 10.mp3.
        assert_eq!(pl.current().unwrap().path, opened);
        assert_eq!(pl.next().unwrap().path, dir.join("10.mp3"));
        assert_eq!(pl.next().unwrap().path, dir.join("1.jpg"));
        assert_eq!(pl.next().unwrap().path, opened, "обход по кругу");
        assert_eq!(pl.prev().unwrap().path, dir.join("1.jpg"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn playlist_empty_and_single() {
        let mut pl = Playlist::default();
        assert!(pl.is_empty());
        assert!(pl.next().is_none());
        assert!(pl.prev().is_none());
        assert!(pl.current().is_none());

        let dir = std::env::temp_dir().join("koma-test-single");
        std::fs::create_dir_all(&dir).unwrap();
        let only = dir.join("only.flac");
        std::fs::write(&only, b"x").unwrap();
        let mut pl = Playlist::new_around(&only);
        assert_eq!(pl.len(), 1);
        // Один элемент: next возвращает тот же файл, курсор не смещается.
        assert_eq!(pl.next().unwrap().path, only);
        assert_eq!(pl.current().unwrap().path, only);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Скан плейлиста: подкаталоги и неподдерживаемые файлы игнорируются,
    /// смешанная папка даёт полный список в натуральном порядке.
    #[test]
    fn scan_playlist_skips_dirs_and_unsupported() {
        let dir = std::env::temp_dir().join("koma-test-scan");
        std::fs::create_dir_all(&dir).unwrap();
        let subdir = dir.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();
        // Изображение внутри подкаталога не должно попасть в плейлист.
        std::fs::write(subdir.join("nested.png"), b"x").unwrap();
        std::fs::write(dir.join("readme.txt"), b"x").unwrap();
        std::fs::write(dir.join("10.jpg"), b"x").unwrap();
        std::fs::write(dir.join("2.flac"), b"x").unwrap();
        std::fs::write(dir.join("1.mkv"), b"x").unwrap();

        let opened = dir.join("2.flac");
        let pl = Playlist::new_around(&opened);
        assert_eq!(
            pl.len(),
            3,
            "только файлы верхнего уровня поддерживаемых типов"
        );
        // Обход от курсора открытого файла: плейлист отсортирован натурально
        // (1.mkv < 2.flac < 10.jpg), обход идёт по кругу от 2.flac.
        let names: Vec<String> = {
            let mut cur = Playlist::new_around(&opened);
            let mut out = Vec::new();
            for _ in 0..cur.len() {
                let name = cur
                    .current()
                    .unwrap()
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push(name);
                cur.next();
            }
            out
        };
        assert_eq!(
            names,
            ["2.flac", "10.jpg", "1.mkv"],
            "натуральный циклический порядок"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Открытый файл, отсутствующий на диске (или не попавший в скан):
    /// плейлист строится вокруг родительской папки, курсор — 0.
    #[test]
    fn new_around_missing_file_falls_back_to_index_zero() {
        let dir = std::env::temp_dir().join("koma-test-missing");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), b"x").unwrap();
        std::fs::write(dir.join("b.png"), b"x").unwrap();

        let ghost = dir.join("deleted.png");
        let pl = Playlist::new_around(&ghost);
        assert_eq!(pl.len(), 2, "файлы папки найдены");
        assert_eq!(
            pl.current().unwrap().path,
            dir.join("a.png"),
            "курсор на первом элементе"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Аудио-расширения контейнеров (m4a/aif) не путаются с видео (m4v).
    #[test]
    fn classify_container_audio_vs_video() {
        assert_eq!(classify(Path::new("x/song.m4a")), Some(MediaKind::Audio));
        assert_eq!(classify(Path::new("x/clip.m4v")), Some(MediaKind::Video));
        assert_eq!(classify(Path::new("x/a.IFI")), None);
        assert_eq!(classify(Path::new("x/a.aif")), Some(MediaKind::Audio));
    }

    /// Режим фото: step_kind листает только изображения, пропуская аудио/видео.
    #[test]
    fn step_kind_skips_other_kinds() {
        let dir = std::env::temp_dir().join("koma-test-stepkind");
        std::fs::create_dir_all(&dir).unwrap();
        let names = ["a.jpg", "b.flac", "c.mp4", "d.png", "e.mkv", "f.webp"];
        for n in names {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        // Порядок: a.jpg, b.flac, c.mp4, d.png, e.mkv, f.webp.
        let mut pl = Playlist::new_around(&dir.join("a.jpg"));
        assert_eq!(pl.len(), 6);
        assert_eq!(
            pl.step_kind(1, MediaKind::Image).unwrap().path,
            dir.join("d.png")
        );
        assert_eq!(
            pl.step_kind(1, MediaKind::Image).unwrap().path,
            dir.join("f.webp")
        );
        // Через круг назад: f.webp → d.png → a.jpg.
        assert_eq!(
            pl.step_kind(-1, MediaKind::Image).unwrap().path,
            dir.join("d.png")
        );
        assert_eq!(
            pl.step_kind(-1, MediaKind::Image).unwrap().path,
            dir.join("a.jpg")
        );
        // Единственное изображение: курсор не двигается.
        let mut one = Playlist::new_around(&dir.join("a.jpg"));
        // Сузим плейлист до одного элемента вручную (файлы уже на диске).
        one.items.truncate(1);
        one.index = 0;
        assert_eq!(
            one.step_kind(1, MediaKind::Image).unwrap().path,
            dir.join("a.jpg")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// step_kind: в плейлисте нет изображений — None.
    #[test]
    fn step_kind_no_target_kind() {
        let mut pl = Playlist {
            items: vec![MediaFile {
                path: PathBuf::from("/x/a.mp3"),
                kind: MediaKind::Audio,
            }],
            index: 0,
            ..Default::default()
        };
        assert!(pl.step_kind(1, MediaKind::Image).is_none());
    }

    /// Удаление из плейлиста: текущий сдвигается, последний элемент — к
    /// новому последнему, пустой плейлист — None.
    #[test]
    fn remove_updates_cursor() {
        let dir = std::env::temp_dir().join("koma-test-remove");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.jpg"), b"x").unwrap();
        std::fs::write(dir.join("2.png"), b"x").unwrap();
        std::fs::write(dir.join("3.jpg"), b"x").unwrap();
        let mut pl = Playlist::new_around(&dir.join("2.png"));
        assert_eq!(pl.position(), 1);
        // Удаление текущего: следующим становится 3.jpg (та же позиция).
        let next = pl.remove(&dir.join("2.png")).cloned().unwrap();
        assert_eq!(next.path, dir.join("3.jpg"));
        assert_eq!(pl.len(), 2);
        // Удаление последнего: курсор к новому последнему.
        let last = pl.remove(&dir.join("3.jpg")).cloned().unwrap();
        assert_eq!(last.path, dir.join("1.jpg"));
        // Полная очистка.
        assert!(pl.remove(&dir.join("1.jpg")).is_none());
        assert!(pl.is_empty());
        assert_eq!(pl.position(), 0);
        // Чужой путь — ничего не меняется.
        let mut again = Playlist::new_around(&dir.join("1.jpg"));
        assert!(!again.remove(&dir.join("ghost.png")).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Переименование: путь обновлён, курсор следует за элементом.
    #[test]
    fn replace_path_renames() {
        let dir = std::env::temp_dir().join("koma-test-rename");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.jpg"), b"x").unwrap();
        std::fs::write(dir.join("b.jpg"), b"x").unwrap();
        let mut pl = Playlist::new_around(&dir.join("a.jpg"));
        let new_path = dir.join("renamed.jpg");
        assert!(pl.replace_path(&dir.join("a.jpg"), new_path.clone()));
        assert_eq!(
            pl.current().unwrap().path,
            new_path,
            "курсор следует за файлом"
        );
        // Чужой путь — false.
        assert!(!pl.replace_path(&dir.join("nope.jpg"), new_path.clone()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn repeat_modes_and_track_ended() {
        let dir = std::env::temp_dir().join("koma-test-repeat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.flac"), b"x").unwrap();
        std::fs::write(dir.join("2.flac"), b"x").unwrap();
        let mut pl = Playlist::new_around(&dir.join("1.flac"));

        // 1. RepeatMode::Track - повторяет текущий трек
        pl.set_repeat_mode(RepeatMode::Track);
        assert_eq!(pl.on_track_ended().unwrap().path, dir.join("1.flac"));
        assert_eq!(pl.on_track_ended().unwrap().path, dir.join("1.flac"));

        // 2. RepeatMode::Off - доходит до конца и останавливается (None)
        pl.set_repeat_mode(RepeatMode::Off);
        assert_eq!(pl.on_track_ended().unwrap().path, dir.join("2.flac"));
        assert!(
            pl.on_track_ended().is_none(),
            "конец списка в режиме Off возвращает None"
        );

        // 3. RepeatMode::All - зацикливается по кругу
        pl.set_repeat_mode(RepeatMode::All);
        assert_eq!(pl.on_track_ended().unwrap().path, dir.join("1.flac"));
        assert_eq!(pl.on_track_ended().unwrap().path, dir.join("2.flac"));
        assert_eq!(pl.on_track_ended().unwrap().path, dir.join("1.flac"));

        // 4. Одиночный трек в плейлисте: RepeatMode::Track возвращает его же
        let mut single_pl = Playlist::new_around(&dir.join("1.flac"));
        single_pl.items.truncate(1);
        single_pl.set_repeat_mode(RepeatMode::Track);
        assert_eq!(single_pl.on_track_ended().unwrap().path, dir.join("1.flac"));
        assert_eq!(single_pl.on_track_ended().unwrap().path, dir.join("1.flac"));

        // Single track with RepeatMode::Off returns None on end
        single_pl.set_repeat_mode(RepeatMode::Off);
        assert!(single_pl.on_track_ended().is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn music_navigation_keeps_history_across_scans_and_mutations() {
        let make = |names: &[&str]| Playlist {
            items: names
                .iter()
                .map(|name| MediaFile {
                    path: PathBuf::from(*name),
                    kind: classify(Path::new(name)).unwrap(),
                })
                .collect(),
            ..Default::default()
        };
        let names = ["a.wav", "b.jpg", "c.mp3", "d.flac", "e.mkv"];
        let mut pl = make(&names);
        assert_eq!(pl.step_audio(-1).unwrap().path, Path::new("d.flac"));
        assert!(pl.on_track_ended().is_none());
        assert_eq!(pl.step_audio(1).unwrap().path, Path::new("a.wav"));
        pl.set_shuffle(true);
        let second = pl.on_track_ended().unwrap().path.clone();
        let mut scan = make(&names);
        assert!(scan.jump_to(&second));
        scan.inherit_playback(&pl);
        let third = scan.on_track_ended().unwrap().path.clone();
        assert_ne!(third, second);
        assert_ne!(third, Path::new("a.wav"));
        assert!(scan.on_track_ended().is_none());
        scan.set_repeat_mode(RepeatMode::All);
        assert_eq!(scan.on_track_ended().unwrap().path, Path::new("a.wav"));
        assert_eq!(scan.step_audio(-1).unwrap().path, third);
        assert!(scan.jump_to(&second));
        assert_eq!(scan.remove(Path::new("b.jpg")).unwrap().path, second);
        assert_eq!(scan.step_audio(-1).unwrap().path, third);
        let mut changed = make(&["a.wav", "c.mp3", "d.flac", "f.wav"]);
        assert!(changed.jump_to(&third));
        changed.inherit_playback(&scan);
        assert_eq!(changed.step_audio(1).unwrap().path, second);
        assert_eq!(changed.step_audio(1).unwrap().path, Path::new("f.wav"));
    }

    #[test]
    fn shuffle_traverses_all_tracks_without_repeats() {
        let dir = std::env::temp_dir().join("koma-test-shuffle");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 1..=5 {
            std::fs::write(dir.join(format!("{i}.mp3")), b"x").unwrap();
        }
        let mut pl = Playlist::new_around(&dir.join("1.mp3"));
        pl.set_shuffle(true);
        assert!(pl.is_shuffle());

        let mut visited = std::collections::HashSet::new();
        visited.insert(pl.current().unwrap().path.clone());

        // Обходим оставшиеся 4 трека
        for _ in 0..4 {
            let next = pl.next().unwrap();
            let inserted = visited.insert(next.path.clone());
            assert!(
                inserted,
                "в режиме shuffle каждый трек посещается ровно один раз"
            );
        }
        assert_eq!(visited.len(), 5, "все 5 треков пройдены без повторов");

        std::fs::remove_dir_all(&dir).ok();
    }
}
