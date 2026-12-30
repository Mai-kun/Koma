//! Media routing, folder discovery and playback order. Only an explicitly
//! opened file gets a header probe. No route initializes a decoder.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// Тип медиафайла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Audio,
    Video,
}

// Dialog filters, folder membership and Windows registrations. Keep the
// literal slice syntax consumed by scripts/portable.py::extensions.
pub(crate) const IMAGE_EXTS: &[&str] = &[
    "jpg",
    "jpeg",
    "jpe",
    "jfif",
    "png",
    "bmp",
    "webp",
    "qoi",
    "ppm",
    "pgm",
    "pam",
    "pfm",
    "jxl",
    "hdr",
    "ff",
    "farbfeld",
    "tga",
    "ico",
    "pbm",
    "pnm",
    #[cfg(windows)]
    "tif",
    #[cfg(windows)]
    "tiff",
    #[cfg(windows)]
    "avif",
    #[cfg(windows)]
    "heic",
    #[cfg(windows)]
    "heif",
    "gif",
    "apng",
];
pub(crate) const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "opus", "wav", "m4a", "aac", "aif", "aiff", "alac", "caf", "ac3",
    "eac3", "wma", "mp2", "aifc", "m4b", "mka", "weba", "wave",
];
pub(crate) const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "avi", "mov", "ts", "m2ts", "flv", "wmv", "mpg", "mpeg", "m4v", "ogv",
    "3gp", "vob", "asf", "mts", "m2t",
];
pub(crate) const PLAYLIST_EXTS: &[&str] = &["m3u", "m3u8"];

/// One display name per family in the Windows manager. A shared container
/// name does not imply support for every stream it can hold.
#[cfg(any(windows, test))]
pub(crate) fn format_family(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG",
        "png" | "apng" => "PNG",
        "gif" => "GIF",
        "tga" => "Truevision TGA",
        "ico" => "Windows Icon",
        "pbm" => "Portable Bitmap",
        "pnm" => "Portable Anymap",
        "tif" | "tiff" => "TIFF",
        "avif" => "AVIF · декодер Windows",
        "heic" | "heif" => "HEIF · декодер Windows",
        "bmp" => "Windows Bitmap",
        "webp" => "WebP",
        "qoi" => "Quite OK Image",
        "ppm" => "Portable Pixmap",
        "pgm" => "Portable Graymap",
        "pam" => "Portable Arbitrary Map",
        "pfm" => "Portable Float Map",
        "jxl" => "JPEG XL",
        "hdr" => "Radiance HDR",
        "ff" | "farbfeld" => "Farbfeld",
        "flac" => "FLAC",
        "mp3" => "MPEG Audio Layer III",
        "mp2" => "MPEG Audio Layer II",
        "ac3" => "Dolby Digital",
        "eac3" => "Dolby Digital Plus",
        "wma" => "Windows Media Audio",
        "ogg" | "oga" => "Ogg Audio",
        "opus" => "Ogg Opus",
        "wav" | "wave" => "Waveform Audio",
        "m4a" | "m4b" => "MPEG-4 Audio",
        "aac" => "AAC · декодер Windows",
        "mka" => "Matroska Audio",
        "weba" => "WebM Audio",
        "asf" => "Advanced Systems Format",
        "aif" | "aiff" | "aifc" => "AIFF",
        "alac" => "Apple Lossless",
        "caf" => "Core Audio Format",
        "mp4" | "m4v" => "MPEG-4 Video",
        "mkv" => "Matroska",
        "webm" => "WebM",
        "avi" => "Audio Video Interleave",
        "mov" => "QuickTime",
        "ts" | "m2ts" | "mts" | "m2t" => "MPEG Transport Stream",
        "flv" => "Flash Video",
        "wmv" => "Windows Media Video",
        "mpg" | "mpeg" => "MPEG Video",
        "ogv" => "Ogg Video",
        "3gp" => "3GPP",
        "vob" => "DVD Video Object",
        _ => "",
    }
}

/// A lossy label must never become the path for a subsequent file action.
pub fn media_path_text(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("Путь к файлу содержит недопустимые символы Unicode"))
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

pub(crate) fn is_playlist(path: &Path) -> bool {
    has_extension(path, PLAYLIST_EXTS)
}

/// No file access. This is the only classifier used for unselected siblings.
pub(crate) fn classify_extension(path: &Path) -> Option<MediaKind> {
    if crate::archive::is_archive_path(path) {
        return Some(MediaKind::Image);
    }
    [
        (MediaKind::Image, IMAGE_EXTS),
        (MediaKind::Audio, AUDIO_EXTS),
        (MediaKind::Video, VIDEO_EXTS),
    ]
    .into_iter()
    .find_map(|(kind, extensions)| has_extension(path, extensions).then_some(kind))
}

/// Probe only a selected regular file, on a worker or before creating the UI.
/// The real decoder still validates the contents. An explicit local playlist
/// has its own parser and must never be treated as an audio stream.
pub fn classify(path: &Path) -> Option<MediaKind> {
    if is_playlist(path) {
        return None;
    }
    let hint = classify_extension(path);
    if crate::archive::is_archive_path(path) {
        return hint;
    }
    read_header(path, hint).or(hint)
}

fn read_header(path: &Path, hint: Option<MediaKind>) -> Option<MediaKind> {
    use std::io::Read;
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
        && !matches!(
            prefix.kind(),
            std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
        )
    {
        return None;
    }
    if !path.is_file() {
        return None;
    }
    let mut header = [0; 512];
    let n = std::fs::File::open(path).ok()?.read(&mut header).ok()?;
    signature(&header[..n], hint)
}

fn signature(bytes: &[u8], hint: Option<MediaKind>) -> Option<MediaKind> {
    use MediaKind::*;
    let starts = |prefix: &[u8]| bytes.starts_with(prefix);
    if starts(b"RIFF") {
        return match bytes.get(8..12)? {
            b"WAVE" => Some(Audio),
            b"WEBP" => Some(Image),
            b"AVI " => Some(Video),
            _ => None,
        };
    }
    if starts(b"\x89PNG\r\n\x1a\n")
        || starts(b"\xff\xd8\xff")
        || starts(b"GIF87a")
        || starts(b"GIF89a")
        || starts(b"BM")
        || starts(b"II*\0")
        || starts(b"MM\0*")
        || starts(b"\0\0\x01\0")
        || starts(b"qoif")
        || starts(b"farbfeld")
        || starts(b"#?RADIANCE")
        || starts(b"#?RGBE")
        || starts(b"\xff\x0a")
        || starts(b"\0\0\0\x0cJXL \r\n\x87\n")
        || matches!(bytes, [b'P', b'1'..=b'7' | b'f' | b'F', space, ..] if space.is_ascii_whitespace())
    {
        return Some(Image);
    }
    if starts(b"fLaC")
        || starts(b"ID3")
        || starts(b"caff\0\x01")
        || (starts(b"FORM") && matches!(bytes.get(8..12), Some(b"AIFF" | b"AIFC")))
    {
        return Some(Audio);
    }
    if starts(b"OggS\0") {
        // First packet follows the variable-size segment table. Do not
        // reinterpret an OGV with a non-video first stream as audio.
        if let Some(&segments) = bytes.get(26)
            && let Some(first) = bytes.get(27 + usize::from(segments)..)
            && first.starts_with(b"\x80theora")
        {
            return Some(Video);
        }
        return Some(if hint == Some(Video) { Video } else { Audio });
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        return match bytes.get(8..12)? {
            b"M4A " | b"M4B " => Some(Audio),
            // Still-image brands must never enter the video pipeline.
            b"avif" | b"avis" | b"heic" | b"heix" | b"mif1" | b"msf1" => Some(Image),
            _ if hint == Some(Audio) => Some(Audio),
            _ => Some(Video),
        };
    }
    if starts(b"\x1a\x45\xdf\xa3") {
        return Some(if hint == Some(Audio) { Audio } else { Video });
    }
    if starts(b"FLV\x01") || starts(b"\0\0\x01\xba") {
        return Some(Video);
    }
    if hint.is_none() {
        // Weak sync words are only hints for otherwise unknown files.
        if matches!(
            bytes,
            [0xff, 0xe0..=0xfe, _, _, ..] | [0x0b, 0x77, _, _, ..]
        ) {
            return Some(Audio);
        }
        for (start, stride) in [(0, 188), (4, 192)] {
            if (0..3).all(|n| bytes.get(start + n * stride) == Some(&0x47)) {
                return Some(Video);
            }
        }
    }
    None
}

pub(crate) type ResolvedOpen = Rc<dyn Fn(PathBuf, Option<MediaKind>)>;

/// One lazy reader and one pending path. The current media keeps playing
/// until the UI accepts the resolved request through its normal edit guard.
pub(crate) fn explicit_opener(
    generation: Arc<AtomicU64>,
    open: ResolvedOpen,
) -> Rc<dyn Fn(PathBuf)> {
    let serial = std::cell::Cell::new(0_u64);
    let timer = Rc::new(slint::Timer::default());
    let (results, ready) = crossbeam_channel::bounded(1);
    let probe = crate::latest::latest_worker("route-file", move |(id, path): (u64, PathBuf)| {
        let kind = classify(&path);
        let _ = results.send((id, path, kind));
    });
    Rc::new(move |path| {
        let id = serial.get().wrapping_add(1);
        serial.set(id);
        let generation = generation.clone();
        let source = generation.load(AtomicOrdering::Acquire);
        probe((id, path));
        let ready = ready.clone();
        let weak = Rc::downgrade(&timer);
        let open = open.clone();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(8),
            move || {
                while let Ok((result, path, kind)) = ready.try_recv() {
                    if result == id {
                        if let Some(timer) = weak.upgrade() {
                            timer.stop();
                        }
                        if source == generation.load(AtomicOrdering::Acquire) {
                            open(path, kind);
                        }
                        break;
                    }
                }
            },
        );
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
            let kind = if p == path {
                classify(path)
            } else {
                classify_extension(&p)
            };
            if let Some(kind) = kind
                && p.to_str().is_some()
                && p.is_file()
            {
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
static NEXT_QUEUE_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_queue_revision() -> u64 {
    NEXT_QUEUE_REVISION.fetch_add(1, AtomicOrdering::Relaxed)
}

/// A pure EOF choice, tied to the exact occurrence and queue revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GaplessNext {
    pub(crate) revision: u64,
    pub(crate) current_index: usize,
    pub(crate) next_index: usize,
    pub(crate) file: MediaFile,
    shuffle_pos: usize,
}

#[derive(Debug)]
pub struct Playlist {
    // A replacement or mutation invalidates outstanding worker preparations,
    // even if two occurrences have identical paths and labels.
    revision: u64,
    items: Vec<MediaFile>,
    // A user-chosen order must survive opening its next entry. A normal
    // folder queue still discovers new siblings on subsequent scans.
    curated: bool,
    // Sorting the automatic folder queue must preserve audio-only stepping.
    // An explicit selection may intentionally mix audio, stills and video.
    explicit: bool,
    index: usize,
    repeat_mode: RepeatMode,
    shuffle: bool,
    shuffle_order: Vec<usize>,
    shuffle_pos: usize,
    /// Семя для детерминированного генератора случайных чисел перемешивания.
    rng_state: u64,
}

impl Default for Playlist {
    fn default() -> Self {
        Self {
            revision: next_queue_revision(),
            items: Vec::new(),
            curated: false,
            explicit: false,
            index: 0,
            repeat_mode: RepeatMode::default(),
            shuffle: false,
            shuffle_order: Vec::new(),
            shuffle_pos: 0,
            rng_state: 0,
        }
    }
}

impl Clone for Playlist {
    fn clone(&self) -> Self {
        Self {
            revision: next_queue_revision(),
            items: self.items.clone(),
            curated: self.curated,
            explicit: self.explicit,
            index: self.index,
            repeat_mode: self.repeat_mode,
            shuffle: self.shuffle,
            shuffle_order: self.shuffle_order.clone(),
            shuffle_pos: self.shuffle_pos,
            rng_state: self.rng_state,
        }
    }
}

impl Playlist {
    fn changed(&mut self) {
        self.revision = next_queue_revision();
    }

    pub fn selected(items: Vec<MediaFile>, index: usize) -> Self {
        Self {
            items,
            index,
            curated: true,
            explicit: true,
            ..Self::default()
        }
    }

    pub fn is_explicit_mixed(&self) -> bool {
        self.explicit
            && self
                .items
                .first()
                .is_some_and(|first| self.items.iter().any(|item| item.kind != first.kind))
    }

    pub fn curated(&self) -> bool {
        self.curated
    }

    pub fn append(&mut self, items: Vec<MediaFile>) {
        self.changed();
        self.curated = true;
        self.explicit = true;
        let old_len = self.items.len();
        self.items.extend(items);
        if self.shuffle {
            self.shuffle_order.extend(old_len..self.items.len());
        }
    }

    /// The permutation is produced from an immutable snapshot. Map the exact
    /// occurrence (including duplicates) and shuffle history to the new order.
    pub fn reorder(&mut self, order: &[usize]) {
        self.changed();
        debug_assert_eq!(order.len(), self.items.len());
        let mut inverse = vec![0; order.len()];
        let mut items = Vec::with_capacity(order.len());
        for (i, &source) in order.iter().enumerate() {
            inverse[source] = i;
            items.push(self.items[source].clone());
        }
        self.items = items;
        if !self.items.is_empty() {
            self.index = inverse[self.index];
        }
        if self.shuffle {
            for index in &mut self.shuffle_order {
                *index = inverse[*index];
            }
        }
        self.curated = true;
    }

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
        self.changed();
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
        self.changed();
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
        if self.repeat_mode != mode {
            self.repeat_mode = mode;
            self.changed();
        }
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    pub fn set_shuffle(&mut self, shuffle: bool) {
        if self.shuffle != shuffle {
            self.changed();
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
        self.step(dir, !self.explicit, true)
    }

    /// Search without moving either cursor until a match is found. Wrapping
    /// the same permutation makes Previous retrace Next across the boundary.
    fn step_position(&self, dir: isize, audio_only: bool, wrap: bool) -> Option<(usize, usize)> {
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
                *self.shuffle_order.get(pos)?
            } else {
                pos
            };
            if !audio_only || self.items.get(idx)?.kind == MediaKind::Audio {
                return Some((idx, pos));
            }
        }
        None
    }

    fn step(&mut self, dir: isize, audio_only: bool, wrap: bool) -> Option<&MediaFile> {
        let (index, pos) = self.step_position(dir, audio_only, wrap)?;
        self.index = index;
        self.shuffle_pos = pos;
        self.changed();
        self.current()
    }

    /// The same EOF order used by ordinary advance; this never probes paths
    /// or moves the cursor. Unsupported, missing or replaced sources are
    /// rejected by the preparation worker, not by this pure routing model.
    pub(crate) fn peek_gapless_next(&self) -> Option<GaplessNext> {
        if self.current()?.kind != MediaKind::Audio || self.repeat_mode == RepeatMode::Track {
            return None;
        }
        let (next_index, shuffle_pos) =
            self.step_position(1, !self.explicit, self.repeat_mode == RepeatMode::All)?;
        let file = self.items.get(next_index)?;
        if next_index == self.index || file.kind != MediaKind::Audio {
            return None;
        }
        Some(GaplessNext {
            revision: self.revision,
            current_index: self.index,
            next_index,
            shuffle_pos,
            file: file.clone(),
        })
    }

    /// Adopt exactly the prepared successor, with no path search and no
    /// shuffle jump (which would alter the order/history).
    pub(crate) fn commit_gapless(&mut self, next: &GaplessNext) -> Option<&MediaFile> {
        if self.peek_gapless_next().as_ref() != Some(next) {
            return None;
        }
        self.index = next.next_index;
        self.shuffle_pos = next.shuffle_pos;
        self.changed();
        self.current()
    }

    pub fn on_track_ended(&mut self) -> Option<&MediaFile> {
        let audio_only = self.current()?.kind == MediaKind::Audio && !self.explicit;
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
        self.index_of(path).is_some_and(|pos| self.jump_index(pos))
    }

    pub fn jump_index(&mut self, pos: usize) -> bool {
        if pos >= self.items.len() {
            return false;
        }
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
        if self.index != pos {
            self.index = pos;
            self.changed();
        }
        true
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
                self.changed();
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
        // A filesystem operation invalidates all occurrences. Removing one
        // entry from the music panel uses remove_at and never unlinks it.
        if self.curated {
            self.changed();
            let mut offsets = Vec::with_capacity(self.len());
            let mut kept = 0;
            self.items.retain(|file| {
                offsets.push(kept);
                kept += usize::from(file.path != path);
                file.path != path
            });
            self.index = offsets[self.index].min(kept.saturating_sub(1));
            if self.shuffle {
                self.shuffle_order.retain_mut(|i| {
                    let before = offsets[*i];
                    let after = offsets.get(*i + 1).copied().unwrap_or(kept);
                    *i = before;
                    before < after
                });
                self.sync_shuffle_pos();
            }
        } else {
            self.remove_at(pos);
        }
        self.current()
    }

    pub fn remove_at(&mut self, pos: usize) {
        self.changed();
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
    }

    /// Переименование файла на диске: обновить путь в плейлисте. Курсор
    /// следует за переименованным элементом. Возвращает true, если файл
    /// был найден.
    pub fn replace_path(&mut self, old: &Path, new: PathBuf) -> bool {
        let mut found = false;
        for item in &mut self.items {
            if item.path == old {
                item.path.clone_from(&new);
                found = true;
            }
        }
        if found {
            self.changed();
        }
        found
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
    fn inventory_has_unique_eligible_extensions_and_named_families() {
        let mut inventory = std::collections::BTreeSet::new();
        let mut families = std::collections::BTreeMap::new();
        for (kind, members) in [
            (MediaKind::Image, IMAGE_EXTS),
            (MediaKind::Audio, AUDIO_EXTS),
            (MediaKind::Video, VIDEO_EXTS),
        ] {
            for &ext in members {
                assert!(inventory.insert(ext), "Duplicate extension {ext}");
                let path = PathBuf::from(format!("file.{}", ext.to_ascii_uppercase()));
                assert_eq!(classify_extension(&path), Some(kind));
                assert!(!is_playlist(&path));
                let family = format_family(ext);
                assert!(!family.trim().is_empty(), "Missing name for {ext}");
                assert_eq!(*families.entry(family).or_insert(kind), kind);
            }
        }
        for (family, members) in [
            ("JPEG", &["jpg", "jpeg", "jpe", "jfif"][..]),
            ("Farbfeld", &["ff", "farbfeld"]),
            ("AIFF", &["aif", "aiff"]),
            ("MPEG Video", &["mpg", "mpeg"]),
        ] {
            for &ext in members {
                assert!(inventory.contains(ext));
                assert_eq!(format_family(ext), family);
            }
        }
        assert_ne!(format_family("jxl"), format_family("jpg"));
        assert_ne!(format_family("mp2"), format_family("mp3"));
        assert_ne!(format_family("mp4"), format_family("m4a"));
    }

    #[test]
    fn explicit_mixed_order_survives_audio_transitions() {
        let items = ["a.wav", "b.png", "a.wav", "c.mp4"].map(|name| MediaFile {
            path: name.into(),
            kind: classify_extension(Path::new(name)).unwrap(),
        });
        let mut list = Playlist::selected(items.to_vec(), 0);
        list.set_repeat_mode(RepeatMode::Off);
        assert_eq!(list.on_track_ended().unwrap().path, Path::new("b.png"));
        assert_eq!(list.next().unwrap().path, Path::new("a.wav"));
        assert_eq!(list.step_audio(1).unwrap().path, Path::new("c.mp4"));
        assert!(list.on_track_ended().is_none());
    }

    fn gapless_fixture(items: &[(&str, MediaKind)], index: usize) -> Playlist {
        Playlist::selected(
            items
                .iter()
                .map(|(name, kind)| MediaFile {
                    path: (*name).into(),
                    kind: *kind,
                })
                .collect(),
            index,
        )
    }

    #[test]
    fn gapless_duplicate_path_commits_exact_second_occurrence_and_eof() {
        let mut list = gapless_fixture(
            &[("a.wav", MediaKind::Audio), ("a.wav", MediaKind::Audio)],
            0,
        );
        let next = list.peek_gapless_next().unwrap();
        assert_eq!((next.current_index, next.next_index), (0, 1));
        assert_eq!(list.position(), 0);
        assert_eq!(list.commit_gapless(&next).unwrap().path, Path::new("a.wav"));
        assert_eq!(list.position(), 1);
        assert!(list.commit_gapless(&next).is_none());
        assert!(list.peek_gapless_next().is_none());
        list.set_repeat_mode(RepeatMode::All);
        let wrapped = list.peek_gapless_next().unwrap();
        assert_eq!((wrapped.current_index, wrapped.next_index), (1, 0));
        assert!(list.commit_gapless(&wrapped).is_some());
        assert_eq!(list.position(), 0);
        list.set_repeat_mode(RepeatMode::Track);
        assert!(list.peek_gapless_next().is_none());
    }

    #[test]
    fn gapless_shuffle_matches_ordinary_eof_and_revision_rejects_mutations() {
        let mut list = gapless_fixture(
            &[
                ("a.wav", MediaKind::Audio),
                ("b.flac", MediaKind::Audio),
                ("a.wav", MediaKind::Audio),
                ("c.wav", MediaKind::Audio),
            ],
            0,
        );
        list.set_shuffle(true);
        let first = list.peek_gapless_next().unwrap();
        let mut ordinary = list.clone();
        let expected = ordinary.on_track_ended().unwrap().clone();
        assert_eq!(first.file, expected);
        assert_eq!(first.next_index, ordinary.position());
        assert!(list.commit_gapless(&first).is_some());
        assert_eq!(list.position(), ordinary.position());
        let next = list.peek_gapless_next().unwrap();
        let mut replacement = list.clone();
        assert!(replacement.commit_gapless(&next).is_none());
        list.reorder(&[0, 1, 2, 3]);
        assert!(list.commit_gapless(&next).is_none());
        let next = list.peek_gapless_next().unwrap();
        list.set_repeat_mode(RepeatMode::All);
        assert!(list.commit_gapless(&next).is_none());
        let next = list.peek_gapless_next().unwrap();
        list.replace_path(Path::new("a.wav"), PathBuf::from("a2.wav"));
        assert!(list.commit_gapless(&next).is_none());
    }

    #[test]
    fn gapless_rejects_append_remove_jump_and_aba_repeat_changes() {
        fn fresh() -> Playlist {
            gapless_fixture(
                &[
                    ("a.wav", MediaKind::Audio),
                    ("b.flac", MediaKind::Audio),
                    ("c.wav", MediaKind::Audio),
                ],
                0,
            )
        }
        let mut list = fresh();
        let pending = list.peek_gapless_next().unwrap();
        list.append(vec![MediaFile {
            path: "d.wav".into(),
            kind: MediaKind::Audio,
        }]);
        assert!(list.commit_gapless(&pending).is_none());
        let pending = list.peek_gapless_next().unwrap();
        list.remove_at(3);
        assert!(list.commit_gapless(&pending).is_none());
        let pending = list.peek_gapless_next().unwrap();
        assert!(list.jump_index(1));
        assert!(list.jump_index(0));
        assert!(list.commit_gapless(&pending).is_none());
        let pending = list.peek_gapless_next().unwrap();
        list.set_repeat_mode(RepeatMode::All);
        list.set_repeat_mode(RepeatMode::Off);
        assert!(list.commit_gapless(&pending).is_none());
        let pending = list.peek_gapless_next().unwrap();
        list.set_shuffle(true);
        list.set_shuffle(false);
        assert!(list.commit_gapless(&pending).is_none());
    }

    #[test]
    fn gapless_stop_and_mixed_non_audio_use_ordinary_fallback() {
        let mut mixed = gapless_fixture(
            &[
                ("a.wav", MediaKind::Audio),
                ("b.mp4", MediaKind::Video),
                ("c.flac", MediaKind::Audio),
            ],
            0,
        );
        assert!(mixed.peek_gapless_next().is_none());
        assert_eq!(mixed.on_track_ended().unwrap().kind, MediaKind::Video);
        assert!(mixed.peek_gapless_next().is_none());
        let mut ordinary = gapless_fixture(
            &[
                ("a.wav", MediaKind::Audio),
                ("b.png", MediaKind::Image),
                ("c.flac", MediaKind::Audio),
            ],
            0,
        );
        ordinary.explicit = false;
        let next = ordinary.peek_gapless_next().unwrap();
        assert_eq!(next.next_index, 2);
        assert!(ordinary.commit_gapless(&next).is_some());
        let mut singleton = gapless_fixture(&[("a.wav", MediaKind::Audio)], 0);
        singleton.set_repeat_mode(RepeatMode::All);
        assert!(singleton.peek_gapless_next().is_none());
        assert!(Playlist::default().peek_gapless_next().is_none());
    }

    #[test]
    fn explicit_mixed_queue_keeps_occurrences_and_archive_paths() {
        let items = [
            ("a.png", MediaKind::Image),
            ("b.mp4", MediaKind::Video),
            ("c.flac", MediaKind::Audio),
            ("a.png", MediaKind::Image),
        ]
        .into_iter()
        .map(|(path, kind)| MediaFile {
            path: path.into(),
            kind,
        })
        .collect::<Vec<_>>();
        let mut queue = Playlist::selected(items.clone(), 0);
        assert!(queue.is_explicit_mixed());
        assert_eq!(queue.next().unwrap().kind, MediaKind::Video);
        assert_eq!(queue.next().unwrap().kind, MediaKind::Audio);
        assert_eq!(queue.next().unwrap().kind, MediaKind::Image);
        assert_eq!(queue.position(), 3);
        assert!(
            !Playlist {
                items,
                ..Playlist::default()
            }
            .is_explicit_mixed()
        );
        for ext in ["zip", "CBZ"] {
            assert_eq!(
                classify_extension(Path::new(&format!("book.{ext}"))),
                Some(MediaKind::Image)
            );
        }
        assert!(!IMAGE_EXTS.contains(&"zip"));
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
            assert!(IMAGE_EXTS.contains(&ext));
        }
        for name in ["tracks.m3u", "TRACKS.M3U8"] {
            let path = Path::new(name);
            assert!(is_playlist(path));
            assert_eq!(classify_extension(path), None);
            assert_eq!(classify(path), None);
        }
    }

    #[test]
    fn signatures_override_wrong_names_but_preserve_ambiguous_containers() {
        use MediaKind::*;
        assert_eq!(signature(b"\xff\xd8\xff\xe0", Some(Audio)), Some(Image));
        assert_eq!(signature(b"farbfeld", Some(Video)), Some(Image));
        assert_eq!(signature(b"FLV\x01", Some(Image)), Some(Video));
        assert_eq!(signature(b"FORM....AIFF", Some(Video)), Some(Audio));
        assert_eq!(signature(b"....ftypM4A ", None), Some(Audio));
        assert_eq!(signature(b"....ftypisom", Some(Audio)), Some(Audio));
        assert_eq!(signature(b"....ftypisom", Some(Video)), Some(Video));
        assert_eq!(signature(b"OggS\0\x02", Some(Video)), Some(Video));
        let mut ogv = [0; 35];
        ogv[..4].copy_from_slice(b"OggS");
        ogv[26] = 1;
        ogv[27] = 7;
        ogv[28..].copy_from_slice(b"\x80theora");
        assert_eq!(signature(&ogv, None), Some(Video));
        ogv[26] = 255;
        assert_eq!(signature(&ogv, None), Some(Audio));
        assert_eq!(signature(b"RIFF", None), None);
        assert_eq!(signature(b"....ftyp", None), None);
        assert_eq!(signature(b"\xff\xff\xff\xff", None), None);
    }

    #[test]
    fn only_selected_file_gets_a_probe_in_folder_scan() {
        let dir = std::env::temp_dir().join(format!("koma-routes-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let selected = dir.join("Кадр.mp3");
        let other = dir.join("music");
        let playlist = dir.join("tracks.m3u8");
        std::fs::write(&selected, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(&other, b"fLaC").unwrap();
        std::fs::write(&playlist, b"fLaC").unwrap();
        assert_eq!(classify(&playlist), None);
        assert_eq!(classify_extension(&selected), Some(MediaKind::Audio));
        let items = scan_playlist(&selected);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, MediaKind::Image);
        let list = Playlist::new_around(&other);
        assert_eq!(list.len(), 2);
        assert_eq!(list.current().unwrap().kind, MediaKind::Audio);
        std::fs::remove_dir_all(&dir).unwrap();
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
