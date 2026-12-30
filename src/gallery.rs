//! Галерея изображений: предзагрузка соседних фото (LRU-кэш) и миниатюры
//! ленты (filmstrip).
//!
//! Предзагрузка: `PrefetchCache` хранит до `capacity` декодированных
//! изображений вокруг текущего индекса плейлиста. Задачи декодирования
//! размечаются номером поколения: каждое переключение файла увеличивает
//! генерацию, воркер устаревшего поколения выкидывает результат (быстрое
//! листание не заваливает канал и UI). Запуск - строго в фоновом потоке
//! ПОСЛЕ показа первого кадра (инвариант холодного старта).
//!
//! Миниатюры: `ThumbCache` - ленивое декодирование окна вокруг текущего
//! индекса (120×72), результат - packed RGBA8 для `slint::Image`.
//! Декод - только в рабочих потоках (инвариант №3).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::render::image_pass::DecodedImage;

/// Размер миниатюры ленты (пропорции сохраняются, вписывание в рамку).
pub const THUMB_W: u32 = 120;
pub const THUMB_H: u32 = 72;

/// Лимит кэша предзагрузки в байтах (160 МБ): гарантирует, что предзагрузка
/// не раздувает RAM даже на тяжёлых 4K/8K кадрах.
pub const MAX_PREFETCH_BYTES: usize = 160 * 1024 * 1024;

/// LRU-кэш декодированных изображений с ограничением по числу записей и байтам.
/// Потокобезопасен: воркеры кладут результаты, UI-поток забирает.
pub struct PrefetchCache {
    inner: Mutex<Inner>,
    /// Номер поколения: растёт при каждом переключении; воркеры с чужой
    /// генерацией выкидывают результат (отмена неактуальных задач).
    generation: Arc<AtomicU64>,
    capacity: usize,
}

struct Inner {
    map: HashMap<PathBuf, DecodedImage>,
    /// Порядок использования: front - самый свежий.
    order: VecDeque<PathBuf>,
    /// Пути с запущенным (ещё не завершённым) декодом - не дублируем задачи.
    in_flight: std::collections::HashSet<PathBuf>,
    /// Суммарный размер декодированных пикселей в RAM.
    total_bytes: usize,
    /// Последний целевой файл предзагрузки.
    last_target: Option<PathBuf>,
}

fn image_bytes(img: &DecodedImage) -> usize {
    img.pixels.pixel_count() * img.pixels.bytes_per_pixel()
}

impl PrefetchCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                order: VecDeque::new(),
                in_flight: std::collections::HashSet::new(),
                total_bytes: 0,
                last_target: None,
            }),
            generation: Arc::new(AtomicU64::new(0)),
            capacity: capacity.max(1),
        }
    }

    /// Текущая генерация (воркер запоминает её на старте).
    pub fn generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    /// Подготовить кэш к предзагрузке для целевого файла: если цель изменилась,
    /// увеличивает номер поколения (отменяя фоновые задачи для прошлой цели).
    pub fn prepare_for_target(&self, target: &Path) {
        let mut inner = self.inner.lock().expect("prefetch lock");
        if inner.last_target.as_deref() != Some(target) {
            inner.last_target = Some(target.to_path_buf());
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Переключение файла: устаревшие задачи отменяются (воркеры сверяют
    /// генерацию перед отправкой результата). Возвращает НОВУЮ генерацию.
    #[allow(dead_code)]
    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Взять готовое изображение из кэша (LRU-касание).
    pub fn get(&self, path: &Path) -> Option<DecodedImage> {
        if crate::archive::is_archive_path(path) {
            return None;
        }
        let mut inner = self.inner.lock().expect("prefetch lock");
        let hit = inner.map.contains_key(path);
        tracing::debug!(target: "app", path = %path.display(), hit, "кэш предзагрузки: get");
        if let Some(img) = inner.map.get(path) {
            let img = img.clone();
            let key = path.to_path_buf();
            if let Some(pos) = inner.order.iter().position(|p| *p == key) {
                inner.order.remove(pos);
            }
            inner.order.push_front(key);
            return Some(img);
        }
        None
    }

    /// Положить результат воркера (только актуальной генерации).
    pub fn put(&self, img: DecodedImage, stamp: u64) {
        let path = PathBuf::from(&img.path);
        let mut inner = self.inner.lock().expect("prefetch lock");
        if img.is_archive()
            || crate::archive::is_archive_path(&path)
            || img.page_index() != 0
            || self.generation.load(Ordering::Acquire) != stamp
        {
            inner.in_flight.remove(&path);
            return;
        }
        let bytes = image_bytes(&img);
        if bytes > MAX_PREFETCH_BYTES {
            inner.in_flight.remove(&path);
            return;
        }
        inner.in_flight.remove(&path);
        if inner.map.contains_key(&path) {
            return;
        }
        // Вытеснение самой старой записи сверх ёмкости и бюджета памяти.
        while (inner.map.len() >= self.capacity || inner.total_bytes + bytes > MAX_PREFETCH_BYTES)
            && !inner.order.is_empty()
        {
            let Some(evict) = inner.order.pop_back() else {
                break;
            };
            if let Some(removed) = inner.map.remove(&evict) {
                inner.total_bytes = inner.total_bytes.saturating_sub(image_bytes(&removed));
            }
        }
        inner.total_bytes += bytes;
        inner.map.insert(path.clone(), img);
        inner.order.push_front(path);
    }

    /// Проверить наличие пути в кэше без изменения LRU-порядка.
    #[allow(dead_code)]
    pub fn contains(&self, path: &Path) -> bool {
        let inner = self.inner.lock().expect("prefetch lock");
        inner.map.contains_key(path)
    }

    /// Причина промаха кэша (для логирования).
    pub fn miss_reason(&self, path: &Path) -> &'static str {
        let inner = self.inner.lock().expect("prefetch lock");
        if inner.map.contains_key(path) {
            "hit"
        } else if inner.in_flight.contains(path) {
            "in_flight"
        } else if inner.total_bytes >= MAX_PREFETCH_BYTES {
            "evicted_by_memory_limit"
        } else {
            "not_in_prefetch_window"
        }
    }

    /// Задача ещё не завершена (не спавним дубликат).
    pub fn mark_in_flight(&self, path: &Path) -> bool {
        if crate::archive::is_archive_path(path) {
            return false;
        }
        let mut inner = self.inner.lock().expect("prefetch lock");
        inner.in_flight.len() < 4 && inner.in_flight.insert(path.to_path_buf())
    }

    pub fn finish_failed(&self, path: &Path) {
        self.inner
            .lock()
            .expect("prefetch lock")
            .in_flight
            .remove(path);
    }

    /// Кэш устарел (переименование/удаление/сохранение поверх) - сброс.
    pub fn invalidate(&self, path: &Path) {
        let mut inner = self.inner.lock().expect("prefetch lock");
        if let Some(removed) = inner.map.remove(path) {
            inner.total_bytes = inner.total_bytes.saturating_sub(image_bytes(&removed));
        }
        inner.order.retain(|p| p != path);
        self.bump_generation();
    }

    /// Полный сброс (смена папки/источника).
    #[allow(dead_code)] // используется в тестах и будущих этапах
    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("prefetch lock");
        inner.map.clear();
        inner.order.clear();
        // Запущенные декодеры занимают свои слоты до put/finish_failed.
        // Иначе при смене папки можно превысить лимит и принять старый кадр.
        self.bump_generation();
        inner.last_target = None;
        inner.total_bytes = 0;
    }

    /// Соседи текущего пути на шаг ±`radius` внутри списка путей: пути
    /// для декодирования (без текущего и уже кэшированных).
    pub fn missing_neighbors(
        &self,
        paths: &[PathBuf],
        current: &Path,
        radius: usize,
    ) -> Vec<PathBuf> {
        let radius = radius.min(paths.len().saturating_sub(1));
        if radius == 0 {
            return Vec::new();
        }
        let Some(pos) = paths.iter().position(|p| p == current) else {
            return Vec::new();
        };
        let mut candidates = Vec::new();
        if let Some(next1) = pos.checked_add(1).filter(|p| *p < paths.len()) {
            candidates.push(next1);
        }
        if radius >= 2
            && let Some(next2) = pos.checked_add(2).filter(|p| *p < paths.len())
        {
            candidates.push(next2);
        }
        if let Some(prev1) = pos.checked_sub(1) {
            candidates.push(prev1);
        }
        if radius >= 2
            && let Some(prev2) = pos.checked_sub(2)
        {
            candidates.push(prev2);
        }
        for i in 3..=radius {
            if let Some(next) = pos.checked_add(i).filter(|p| *p < paths.len()) {
                candidates.push(next);
            }
            if let Some(prev) = pos.checked_sub(i) {
                candidates.push(prev);
            }
        }
        let inner = self.inner.lock().expect("prefetch lock");
        let mut out = Vec::new();
        for idx in candidates {
            let p = &paths[idx];
            if p != current
                && !crate::archive::is_archive_path(p)
                && !inner.map.contains_key(p)
                && !inner.in_flight.contains(p)
                && !out.contains(p)
            {
                out.push(p.clone());
            }
        }
        out
    }
}

/// Готовая миниатюра ленты: packed RGBA8 (для `slint::Image`).
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Декод файла и уменьшение до миниатюры ленты (вписывание в
/// [`THUMB_W`]×[`THUMB_H`]). Вызывается ТОЛЬКО из рабочего потока.
pub fn decode_thumbnail(path: &Path) -> anyhow::Result<Thumb> {
    anyhow::ensure!(
        !crate::archive::is_archive_path(path),
        "ZIP: archive thumbnail prefetch is intentionally disabled"
    );
    let img = crate::render::image_pass::decode_image_file(path)?;
    thumb_from_pixels(&img.pixels, img.width, img.height)
}

/// Уменьшение packed RGBA до размера миниатюры: вписывание с
/// сохранением пропорций (билинейный ресайз редактора).
fn thumb_from_pixels(
    pixels: &crate::render::image_edit::Pixels,
    width: u32,
    height: u32,
) -> anyhow::Result<Thumb> {
    // Уже вписывается (маленькое фото) - без ресайза.
    let scale = (THUMB_W as f32 / width.max(1) as f32)
        .min(THUMB_H as f32 / height.max(1) as f32)
        .min(1.0);
    let dst_w = ((width as f32 * scale).round() as u32).max(1);
    let dst_h = ((height as f32 * scale).round() as u32).max(1);
    // Конвертируем только миниатюру, не копируем полноразмерный буфер RGBA8.
    let rgba = if dst_w == width && dst_h == height {
        pixels.to_rgba8()
    } else {
        crate::render::image_edit::resize_pixels(
            pixels,
            width,
            height,
            dst_w,
            dst_h,
            crate::render::image_edit::ResizeMethod::Bilinear,
        )?
        .to_rgba8()
    };
    Ok(Thumb {
        width: dst_w,
        height: dst_h,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Тестовое DecodedImage: путь - единственное, что различает записи кэша.
    fn img(path: &str) -> DecodedImage {
        DecodedImage {
            path: path.to_string(),
            width: 1,
            height: 1,
            pixels: Arc::new(crate::render::image_edit::Pixels::U8(vec![255, 0, 0, 255])),
            hdr: false,
            file_size: 4,
            format: "PNG".into(),
            bit_depth: 8,
            exif: Vec::new(),
            meta: Default::default(),
            bg_thumb: None,
            hist_thumb: None,
            decode_duration: None,
            bg_thumb_duration: None,
            ..DecodedImage::default()
        }
    }

    #[test]
    fn path_cache_drops_nonzero_pages_without_charging_or_evicting() {
        use crate::render::image_pass::TiffPage;

        let mut first = img("scan.tiff");
        first.meta.tiff_page = Some(TiffPage { index: 0, count: 2 });
        let mut second = first.clone();
        second.meta.tiff_page = Some(TiffPage { index: 1, count: 2 });

        let cache = PrefetchCache::new(1);
        assert!(cache.mark_in_flight(Path::new("scan.tiff")));
        cache.put(second.clone(), 0);
        assert!(!cache.contains(Path::new("scan.tiff")));
        assert!(cache.mark_in_flight(Path::new("scan.tiff")));
        cache.put(first, 0);
        cache.put(second, 0);

        assert_eq!(cache.get(Path::new("scan.tiff")).unwrap().page_index(), 0);
        let inner = cache.inner.lock().unwrap();
        assert_eq!(inner.total_bytes, 4);
        assert_eq!(inner.map.len(), 1);
    }

    /// LRU: ёмкость вытесняет самую старую запись; касание обновляет порядок.
    #[test]
    fn lru_eviction_and_touch() {
        let cache = PrefetchCache::new(3);
        cache.put(img("a"), 0);
        cache.put(img("b"), 0);
        cache.put(img("c"), 0);
        // Касаемся a - она становится самой свежей.
        assert!(cache.get(Path::new("a")).is_some());
        cache.put(img("d"), 0);
        // Вытеснена b (была старее a после касания).
        assert!(cache.get(Path::new("a")).is_some(), "свежая осталась");
        assert!(cache.get(Path::new("b")).is_none(), "старейшая вытеснена");
        assert!(cache.get(Path::new("c")).is_some());
        assert!(cache.get(Path::new("d")).is_some());
    }

    /// Устаревшее поколение не попадает в кэш (отмена при листании).
    #[test]
    fn stale_generation_is_dropped() {
        let cache = PrefetchCache::new(5);
        let stamp = cache.bump_generation(); // 0 → 1
        cache.put(img("new"), stamp);
        assert!(cache.get(Path::new("new")).is_some());
        cache.put(img("stale"), stamp - 1);
        assert!(
            cache.get(Path::new("stale")).is_none(),
            "устаревший результат отброшен"
        );
    }

    /// mark_in_flight: true один раз, после put - можно снова.
    #[test]
    fn invalidate_rejects_late_target_and_bounds_decoders() {
        let cache = PrefetchCache::new(5);
        let x = Path::new("x");
        cache.prepare_for_target(x);
        let stamp = cache.generation().load(Ordering::Acquire);
        for p in ["x", "a", "b", "c"] {
            assert!(cache.mark_in_flight(Path::new(p)));
        }
        assert!(!cache.mark_in_flight(Path::new("d")));
        cache.invalidate(x);
        cache.put(img("x"), stamp);
        assert!(cache.get(x).is_none());
        assert!(cache.mark_in_flight(x));
        cache.finish_failed(x);
        assert!(cache.mark_in_flight(x));
    }

    #[test]
    fn in_flight_dedup() {
        let cache = PrefetchCache::new(5);
        assert!(cache.mark_in_flight(Path::new("x")));
        assert!(!cache.mark_in_flight(Path::new("x")), "дубликат не нужен");
        cache.put(img("x"), cache.bump_generation());
        assert!(
            cache.mark_in_flight(Path::new("x")),
            "после завершения задача снова доступна"
        );
    }

    /// Соседи ±2 вокруг текущего индекса; края не паникуют.
    #[test]
    fn missing_neighbors_window() {
        let cache = PrefetchCache::new(8);
        let paths: Vec<PathBuf> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(PathBuf::from)
            .collect();
        // Всё отсутствует: приоритет вперёд (+1, +2, -1, -2) для текущего c - [d, e, b, a].
        let missing = cache.missing_neighbors(&paths, Path::new("c"), 2);
        assert_eq!(
            missing,
            [
                PathBuf::from("d"),
                PathBuf::from("e"),
                PathBuf::from("b"),
                PathBuf::from("a")
            ],
            "{missing:?}"
        );
        // Кэшируем d: соседи больше не содержат d.
        cache.put(img("d"), cache.bump_generation());
        let missing = cache.missing_neighbors(&paths, Path::new("c"), 2);
        assert!(!missing.contains(&PathBuf::from("d")));
        // Текущего нет в списке - пусто.
        assert!(
            cache
                .missing_neighbors(&paths, Path::new("zzz"), 2)
                .is_empty()
        );
        // Край: первый элемент - правые соседи (+1, +2).
        let missing = cache.missing_neighbors(&paths, Path::new("a"), 2);
        assert_eq!(
            missing,
            [PathBuf::from("b"), PathBuf::from("c")],
            "{missing:?}"
        );
    }

    /// invalidate убирает одну запись, clear - весь кэш.
    #[test]
    fn invalidate_and_clear() {
        let cache = PrefetchCache::new(5);
        cache.put(img("a"), cache.bump_generation());
        cache.put(img("b"), cache.bump_generation());
        cache.invalidate(Path::new("a"));
        assert!(cache.get(Path::new("a")).is_none());
        assert!(cache.get(Path::new("b")).is_some());
        cache.clear();
        assert!(cache.get(Path::new("b")).is_none());
    }

    #[test]
    fn clear_rejects_late_results_and_keeps_decoder_limit() {
        let cache = PrefetchCache::new(5);
        for path in ["a", "b", "c", "d"] {
            assert!(cache.mark_in_flight(Path::new(path)));
        }
        cache.clear();
        assert!(!cache.mark_in_flight(Path::new("e")));
        cache.put(img("a"), 0);
        assert!(!cache.contains(Path::new("a")));
        assert!(cache.mark_in_flight(Path::new("a")));
    }

    #[test]
    fn thumbnail_preserves_aspect_and_converts_native_pixels() {
        use crate::render::image_edit::Pixels;
        let pixels = Pixels::U16([65535, 0x8080, 0, 65535].repeat(240 * 60));
        let thumb = thumb_from_pixels(&pixels, 240, 60).unwrap();
        assert_eq!((thumb.width, thumb.height), (120, 30));
        assert_eq!(thumb.rgba, [255, 128, 0, 255].repeat(120 * 30));
        let small = Pixels::U8(vec![1, 2, 3, 4]);
        let thumb = thumb_from_pixels(&small, 1, 1).unwrap();
        assert_eq!((thumb.width, thumb.height), (1, 1));
        assert_eq!(thumb.rgba, [1, 2, 3, 4]);
    }

    #[test]
    fn neighbor_radius_is_bounded_and_excludes_duplicate_current() {
        let cache = PrefetchCache::new(5);
        let paths = ["a", "a", "b"].map(PathBuf::from);
        assert!(cache.missing_neighbors(&paths, &paths[0], 0).is_empty());
        assert_eq!(
            cache.missing_neighbors(&paths, &paths[0], usize::MAX),
            [PathBuf::from("b")]
        );
    }

    #[test]
    fn cache_contains_and_miss_reason() {
        let cache = PrefetchCache::new(2);
        cache.put(img("a"), 0);
        assert!(cache.contains(Path::new("a")));
        assert!(!cache.contains(Path::new("b")));
        assert_eq!(cache.miss_reason(Path::new("a")), "hit");
        assert_eq!(cache.miss_reason(Path::new("b")), "not_in_prefetch_window");
    }
}
