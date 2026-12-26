//! Ленивые метаданные треков для боковой панели «Треки» (аудио-режим).
//!
//! Панель заполняется мгновенно из уже собранного `Playlist` (имена файлов),
//! а теги (Title/Artist), длительность и мини-обложка 40×40 догружаются
//! СТРОГО в фоновом потоке и только при открытии панели (окно вокруг
//! текущего индекса). FFmpeg не вызывается никогда: теги — `lofty`,
//! декодирование обложки — `zune-image`, даунскейл — `fast_image_resize`
//! (общий `render::image_edit::resize_pixels`).
//!
//! Кэш в памяти ограничен [`COVER_BUDGET`] на пиксели обложек (24 МБ
//! ≈ 3900 миниатюр 40×40 RGBA); вытеснение — по порядку вставки (FIFO).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use lofty::prelude::*;
use lofty::probe::Probe;

/// Сторона мини-обложки панели (px).
pub const COVER_PX: u32 = 40;
/// Предел памяти на пиксели обложек (по задаче — ~24 МБ).
const COVER_BUDGET: usize = 24 * 1024 * 1024;
const MAX_TRACKS: usize = 8192;

/// Метаданные одного трека (готовы для UI; чтение — только воркер).
#[derive(Debug, Clone, Default)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
    pub duration_us: Option<u64>,
    /// Мини-обложка: packed RGBA8, вписана в [`COVER_PX`]×[`COVER_PX`].
    pub cover_rgba: Option<Vec<u8>>,
    pub cover_w: u32,
    pub cover_h: u32,
}

impl TrackMeta {
    fn cover_bytes(&self) -> usize {
        self.cover_rgba.as_ref().map_or(0, |v| v.len())
    }
}

/// Кэш метаданных по пути файла с ограничением памяти на обложки.
#[derive(Default)]
pub struct TrackMetaCache {
    map: HashMap<PathBuf, TrackMeta>,
    /// Порядок вставки для вытеснения самых старых записей.
    order: VecDeque<PathBuf>,
    used: usize,
}

impl TrackMetaCache {
    pub fn get(&self, path: &Path) -> Option<&TrackMeta> {
        self.map.get(path)
    }

    pub fn insert(&mut self, path: PathBuf, meta: TrackMeta) {
        if let Some(previous) = self.map.remove(&path) {
            self.used -= previous.cover_bytes();
            self.order.retain(|entry| entry != &path);
        }
        self.used += meta.cover_bytes();
        self.order.push_back(path.clone());
        self.map.insert(path, meta);
        // Вытеснение: обложки 40×40 крошечные, лимит достигается только
        // на очень больших папках — простого FIFO достаточно.
        while self.used > COVER_BUDGET || self.map.len() > MAX_TRACKS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(m) = self.map.remove(&oldest) {
                self.used = self.used.saturating_sub(m.cover_bytes());
            }
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub fn used_bytes(&self) -> usize {
        self.used
    }
}

/// Прочитать теги, длительность и мини-обложку трека БЕЗ FFmpeg
/// (lofty + zune-image + fast_image_resize). Вызывается ТОЛЬКО из
/// фонового потока (инвариант №3: UI не читает диск).
pub fn read_track_meta(path: &Path) -> anyhow::Result<TrackMeta> {
    let tagged = Probe::open(path)?.read()?;
    let duration_us = tagged.properties().duration();
    let duration_us =
        Some(u64::try_from(duration_us.as_micros()).unwrap_or(u64::MAX)).filter(|d| *d > 0);

    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let mut meta = TrackMeta {
        duration_us,
        ..TrackMeta::default()
    };
    if let Some(tag) = tag {
        if let Some(t) = tag.title() {
            meta.title = t.chars().take(512).collect();
        }
        if let Some(a) = tag.artist() {
            meta.artist = a.chars().take(512).collect();
        }
    }
    let pictures = || {
        tagged
            .tags()
            .iter()
            .flat_map(|tag| tag.pictures())
            .filter(|p| !p.data().is_empty())
    };
    let front = lofty::picture::PictureType::CoverFront;
    if let Some(cover) = pictures()
        .filter(|p| p.pic_type() == front)
        .chain(pictures().filter(|p| p.pic_type() != front))
        .take(4)
        .find_map(|p| cover_thumb(p.data()))
    {
        meta.cover_rgba = Some(cover.rgba);
        meta.cover_w = cover.width;
        meta.cover_h = cover.height;
    }
    Ok(meta)
}

struct SmallThumb {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Embedded artwork is optional. Reject oversized headers before allocating
/// the image, including for the full-size view.
pub fn decode_cover(bytes: &[u8]) -> anyhow::Result<crate::render::image_pass::DecodedImage> {
    use zune_core::{bytestream::ZCursor, options::DecoderOptions};
    use zune_image::codecs::ImageFormat;
    anyhow::ensure!(bytes.len() <= 16 * 1024 * 1024, "обложка превышает 16 МиБ");
    let (format, source) = ImageFormat::guess_format(ZCursor::new(bytes))
        .ok_or_else(|| anyhow::anyhow!("неизвестный формат обложки"))?;
    let options = DecoderOptions::default()
        .set_max_width(4096)
        .set_max_height(4096)
        .png_set_decode_animated(false)
        .jxl_set_decode_animated(false);
    let mut decoder = format.decoder_with_options(source, options)?;
    let header = decoder
        .read_headers()?
        .ok_or_else(|| anyhow::anyhow!("нет заголовка обложки"))?;
    let (w, h) = header.dimensions();
    anyhow::ensure!(
        (1..=4096).contains(&w) && (1..=4096).contains(&h),
        "недопустимый размер обложки"
    );
    drop(decoder);
    crate::render::image_pass::decode_image_bytes(bytes)
}

/// Декод байтов обложки (zune-image, без FFmpeg) и даунскейл до
/// вписывания в [`COVER_PX`]×[`COVER_PX`]. Ошибка — просто без обложки.
fn cover_thumb(bytes: &[u8]) -> Option<SmallThumb> {
    let img = decode_cover(bytes).ok()?;
    let (width, height) = (img.width, img.height);
    let scale = (COVER_PX as f32 / width.max(1) as f32)
        .min(COVER_PX as f32 / height.max(1) as f32)
        .min(1.0);
    let dst_w = ((width as f32 * scale).round() as u32).clamp(1, COVER_PX);
    let dst_h = ((height as f32 * scale).round() as u32).clamp(1, COVER_PX);
    let resized = crate::render::image_edit::resize_pixels(
        &img.pixels,
        width,
        height,
        dst_w,
        dst_h,
        crate::render::image_edit::ResizeMethod::Bilinear,
    )
    .ok()?;
    let rgba = resized.to_rgba8();
    Some(SmallThumb {
        width: dst_w,
        height: dst_h,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_from_flac_and_invalid_artwork() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.flac");
        let meta = read_track_meta(&file).unwrap();
        assert_eq!((meta.cover_w, meta.cover_h), (16, 16));
        assert_eq!(meta.cover_bytes(), 16 * 16 * 4);
        assert!(cover_thumb(b"broken").is_none());
        assert!(decode_cover(b"P6\n5000 5000\n255\n").is_err());
    }

    #[test]
    fn replacement_retires_old_cover_and_queue_entry() {
        let mut cache = TrackMetaCache::default();
        let path = PathBuf::from("music.flac");
        cache.insert(
            path.clone(),
            TrackMeta {
                cover_rgba: Some(vec![1; 64]),
                ..TrackMeta::default()
            },
        );
        cache.insert(path, TrackMeta::default());
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.order.len(), 1);
    }

    /// Теги/длительность читаются из WAV без FFmpeg; обложки нет — поля пустые.
    #[test]
    fn read_meta_wav_without_cover() {
        let dir = std::env::temp_dir().join("koma_tracklist_test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("meta.wav");
        let pcm = vec![0.0_f32; 96_000]; // 1 c при 48 кГц
        crate::audio::export::write_wav_file(
            &file,
            &pcm,
            48000,
            2,
            crate::audio::export::WavBitDepth::Pcm16,
        )
        .expect("write test wav");

        let meta = read_track_meta(&file).expect("read track meta");
        assert!(meta.title.is_empty());
        assert!(meta.artist.is_empty());
        assert!(meta.cover_rgba.is_none());
        let dur = meta.duration_us.expect("wav duration known");
        assert!((900_000..=1_100_000).contains(&dur), "dur = {dur}");

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Кэш: лимит 24 МБ вытесняет старые записи (FIFO), учёт только обложек.
    #[test]
    fn cache_budget_evicts_oldest() {
        let mut cache = TrackMetaCache::default();
        // Обложка 40×40 RGBA = 6400 байт; влезает 3932 шт. — кладём 4000.
        let cover = vec![0u8; COVER_PX as usize * COVER_PX as usize * 4];
        for i in 0..4000 {
            let path = PathBuf::from(format!("/tmp/track_{i}.flac"));
            cache.insert(
                path,
                TrackMeta {
                    cover_rgba: Some(cover.clone()),
                    ..TrackMeta::default()
                },
            );
        }
        assert!(
            cache.used_bytes() <= COVER_BUDGET,
            "used = {}",
            cache.used_bytes()
        );
        assert!(cache.len() < 4000, "старые записи вытеснены");
        // Самая старая вытеснена, недавняя — на месте.
        assert!(cache.get(Path::new("/tmp/track_0.flac")).is_none());
        assert!(cache.get(Path::new("/tmp/track_3999.flac")).is_some());
    }

    /// Метаданные без обложек не занимают бюджет.
    #[test]
    fn cache_meta_only_is_free() {
        let mut cache = TrackMetaCache::default();
        for i in 0..1000 {
            cache.insert(
                PathBuf::from(format!("/tmp/m_{i}.mp3")),
                TrackMeta {
                    title: format!("Track {i}"),
                    artist: "Artist".into(),
                    duration_us: Some(169_000_000),
                    ..TrackMeta::default()
                },
            );
        }
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.len(), 1000);
    }
}
