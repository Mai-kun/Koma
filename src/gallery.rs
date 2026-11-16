//! Галерея изображений: предзагрузка соседних фото (LRU-кэш) и миниатюры
//! ленты (filmstrip).
//!
//! Предзагрузка: `PrefetchCache` хранит до `capacity` декодированных
//! изображений вокруг текущего индекса плейлиста. Задачи декодирования
//! размечаются номером поколения: каждое переключение файла увеличивает
//! генерацию, воркер устаревшего поколения выкидывает результат (быстрое
//! листание не заваливает канал и UI). Запуск — строго в фоновом потоке
//! ПОСЛЕ показа первого кадра (инвариант холодного старта).
//!
//! Миниатюры: `ThumbCache` — ленивое декодирование окна вокруг текущего
//! индекса (120×72), результат — packed RGBA8 для `slint::Image`.
//! Декод — только в рабочих потоках (инвариант №3).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::render::image_pass::DecodedImage;

/// Размер миниатюры ленты (пропорции сохраняются, вписывание в рамку).
pub const THUMB_W: u32 = 120;
pub const THUMB_H: u32 = 72;

/// LRU-кэш декодированных изображений (ёмкость — соседние фото ±2).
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
    /// Порядок использования: front — самый свежий.
    order: VecDeque<PathBuf>,
    /// Пути с запущенным (ещё не завершённым) декодом — не дублируем задачи.
    in_flight: std::collections::HashSet<PathBuf>,
}

impl PrefetchCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                order: VecDeque::new(),
                in_flight: std::collections::HashSet::new(),
            }),
            generation: Arc::new(AtomicU64::new(0)),
            capacity: capacity.max(1),
        }
    }

    /// Текущая генерация (воркер запоминает её на старте).
    pub fn generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    /// Переключение файла: устаревшие задачи отменяются (воркеры сверяют
    /// генерацию перед отправкой результата). Возвращает НОВУЮ генерацию.
    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Взять готовое изображение из кэша (LRU-касание).
    pub fn get(&self, path: &Path) -> Option<DecodedImage> {
        let mut inner = self.inner.lock().expect("prefetch lock");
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
        // Устаревшее поколение — результат никому не нужен.
        if self.generation.load(Ordering::Relaxed) != stamp {
            return;
        }
        let path = PathBuf::from(&img.path);
        let mut inner = self.inner.lock().expect("prefetch lock");
        inner.in_flight.remove(&path);
        if inner.map.contains_key(&path) {
            return;
        }
        inner.map.insert(path.clone(), img);
        inner.order.push_front(path);
        // Вытеснение самой старой записи сверх ёмкости.
        while inner.map.len() > self.capacity {
            let Some(evict) = inner.order.pop_back() else { break };
            inner.map.remove(&evict);
        }
    }

    /// Задача ещё не завершена (не спавним дубликат).
    pub fn mark_in_flight(&self, path: &Path) -> bool {
        let mut inner = self.inner.lock().expect("prefetch lock");
        inner.in_flight.insert(path.to_path_buf())
    }

    /// Кэш устарел (переименование/удаление/сохранение поверх) — сброс.
    pub fn invalidate(&self, path: &Path) {
        let mut inner = self.inner.lock().expect("prefetch lock");
        inner.map.remove(path);
        inner.order.retain(|p| p != path);
        inner.in_flight.remove(path);
    }

    /// Полный сброс (смена папки/источника).
    #[allow(dead_code)] // используется в тестах и будущих этапах
    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("prefetch lock");
        inner.map.clear();
        inner.order.clear();
        inner.in_flight.clear();
    }

    /// Соседи текущего пути на шаг ±`radius` внутри списка путей: пути
    /// для декодирования (без текущего и уже кэшированных).
    pub fn missing_neighbors(
        &self,
        paths: &[PathBuf],
        current: &Path,
        radius: usize,
    ) -> Vec<PathBuf> {
        let Some(pos) = paths.iter().position(|p| p == current) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for i in 1..=radius {
            for idx in [
                pos.checked_sub(i),
                pos.checked_add(i).filter(|p| *p < paths.len()),
            ]
            .into_iter()
            .flatten()
            {
                let p = &paths[idx];
                if self.get(p).is_none() && !out.contains(p) {
                    out.push(p.clone());
                }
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
    let img = crate::render::image_pass::decode_image_file(path)?;
    thumb_from_pixels(&img.pixels, img.width, img.height)
}

/// Уменьшение packed RGBA (8 бит) до размера миниатюры: вписывание с
/// сохранением пропорций (Lanczos3 через общий ресайз редактора).
fn thumb_from_pixels(
    pixels: &crate::render::image_edit::Pixels,
    width: u32,
    height: u32,
) -> anyhow::Result<Thumb> {
    let rgba8 = pixels.to_rgba8();
    // Уже вписывается (маленькое фото) — без ресайза.
    let scale = (THUMB_W as f32 / width.max(1) as f32)
        .min(THUMB_H as f32 / height.max(1) as f32)
        .min(1.0);
    let dst_w = ((width as f32 * scale).round() as u32).max(1);
    let dst_h = ((height as f32 * scale).round() as u32).max(1);
    let src = crate::render::image_edit::Pixels::U8(rgba8);
    let resized = if dst_w == width && dst_h == height {
        src
    } else {
        crate::render::image_edit::resize_pixels(&src, width, height, dst_w, dst_h, crate::render::image_edit::ResizeMethod::Bilinear)?
    };
    match resized {
        crate::render::image_edit::Pixels::U8(rgba) => Ok(Thumb {
            width: dst_w,
            height: dst_h,
            rgba,
        }),
        _ => unreachable!("to_rgba8 дал 8 бит — ресайз сохраняет разрядность"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Тестовое DecodedImage: путь — единственное, что различает записи кэша.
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
        }
    }

    /// LRU: ёмкость вытесняет самую старую запись; касание обновляет порядок.
    #[test]
    fn lru_eviction_and_touch() {
        let cache = PrefetchCache::new(3);
        cache.put(img("a"), 0);
        cache.put(img("b"), 0);
        cache.put(img("c"), 0);
        // Касаемся a — она становится самой свежей.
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
        assert!(cache.get(Path::new("stale")).is_none(), "устаревший результат отброшен");
    }

    /// mark_in_flight: true один раз, после put — можно снова.
    #[test]
    fn in_flight_dedup() {
        let cache = PrefetchCache::new(5);
        assert!(cache.mark_in_flight(Path::new("x")));
        assert!(!cache.mark_in_flight(Path::new("x")), "дубликат не нужен");
        cache.put(img("x"), cache.bump_generation());
        assert!(cache.mark_in_flight(Path::new("x")), "после завершения задача снова доступна");
    }

    /// Соседи ±2 вокруг текущего индекса; края не паникуют.
    #[test]
    fn missing_neighbors_window() {
        let cache = PrefetchCache::new(8);
        let paths: Vec<PathBuf> = ["a", "b", "c", "d", "e"].iter().map(PathBuf::from).collect();
        // Всё отсутствует: для текущего c — [b, d, a, e].
        let missing = cache.missing_neighbors(&paths, Path::new("c"), 2);
        assert_eq!(missing, [PathBuf::from("b"), PathBuf::from("d"), PathBuf::from("a"), PathBuf::from("e")], "{missing:?}");
        // Кэшируем b: соседи больше не содержат b.
        cache.put(img("b"), cache.bump_generation());
        let missing = cache.missing_neighbors(&paths, Path::new("c"), 2);
        assert!(!missing.contains(&PathBuf::from("b")));
        // Текущего нет в списке — пусто.
        assert!(cache.missing_neighbors(&paths, Path::new("zzz"), 2).is_empty());
        // Край: первый элемент — только правые соседи (b уже в кэше выше).
        let missing = cache.missing_neighbors(&paths, Path::new("a"), 2);
        assert_eq!(missing, [PathBuf::from("c")], "{missing:?}");
    }

    /// invalidate убирает одну запись, clear — весь кэш.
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
}
