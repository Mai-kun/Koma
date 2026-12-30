//! Пакетная обработка (Batch Export): экспорт папки/выбранных файлов с
//! применёнными коррекциями, ресайзом и выбором формата/качества.
//!
//! Пул потоков (`min(ядра, 4)` воркеров), прогресс (`done/total` через
//! атомики) и отмена (AtomicBool). Исходники не перезаписываются: имена
//! получают суффикс (по умолчанию `_edited`), коллизии — « (2)», « (3)».
//! FFmpeg не вызывается — только zune-image (инвариант №2). Дисковые
//! операции и декодирование — только в воркерах (инвариант №3).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::files::FileVersion;
use crate::render::image_edit::{
    ColorAdjustment, ExportFormat, Pixels, ResizeMethod, export_pixels, resize_pixels,
};

/// Правило ресайза пакета.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BatchResize {
    /// Без изменения размера.
    None,
    /// Ограничение длинной стороны, px (пропорции сохраняются).
    LongSide(u32),
    /// Фиксированный размер (W, H) — без сохранения пропорций.
    Fixed(u32, u32),
}

/// Опции пакета (снимок на момент запуска).
#[derive(Clone)]
pub struct BatchOptions {
    /// Исходные файлы (только изображения — фильтруются заранее).
    pub files: Vec<PathBuf>,
    /// Применить текущую цветокоррекцию/поворот (None — без правок).
    pub correction: Option<BatchCorrection>,
    /// Ресайз.
    pub resize: BatchResize,
    /// Целевой формат.
    pub format: ExportFormat,
    /// Качество JPEG/WebP (1..100).
    pub quality: u8,
    /// Целевая папка (создаётся при отсутствии).
    pub out_dir: PathBuf,
    /// Суффикс имени (по умолчанию `_edited`).
    pub suffix: String,
}

/// Правка, применяемая к каждому файлу пакета (снимок редактора).
#[derive(Clone)]
pub struct BatchCorrection {
    pub color: ColorAdjustment,
    /// Произвольный поворот (выравнивание горизонта), градусы.
    pub straighten: f32,
    /// Автообрезка углов при повороте.
    pub straighten_auto: bool,
}

/// События пакета для UI-потока (канал crossbeam).
#[derive(Debug)]
pub enum BatchEvent {
    /// Один файл обработан (счётчик прогресса уже увеличен).
    FileDone,
    /// Пакет завершён (в т.ч. по отмене): обработано успешно/с ошибками.
    Finished {
        ok: usize,
        failed: usize,
        cancelled: bool,
    },
}

/// Общий для воркеров счётчик прогресса и флаг отмены.
pub struct BatchProgress {
    pub done: AtomicUsize,
    /// Обработано успешно / с ошибками (для итога Finished).
    pub ok_count: AtomicUsize,
    pub failed_count: AtomicUsize,
    /// Keep a bounded UI summary. The worker log records every result.
    pub first_error: OnceLock<String>,
    pub total: usize,
    pub cancel: AtomicBool,
}

impl BatchProgress {
    pub fn new(total: usize) -> Self {
        Self {
            done: AtomicUsize::new(0),
            ok_count: AtomicUsize::new(0),
            failed_count: AtomicUsize::new(0),
            first_error: OnceLock::new(),
            total,
            cancel: AtomicBool::new(false),
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Запустить пакет: события — через канал (UI опрашивает), итог `Finished`
/// отправляется после присоединения воркеров.
pub fn run(
    mut options: BatchOptions,
    progress: Arc<BatchProgress>,
    tx: crossbeam_channel::Sender<BatchEvent>,
) {
    let files = std::mem::take(&mut options.files);
    let n_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4)
        .min(files.len());
    let (job_tx, job_rx) = crossbeam_channel::bounded::<PathBuf>(16);
    let options = Arc::new(options);

    // UI-поток диска не касается: имя цели тоже строится в воркере.
    let mut handles = Vec::new();
    for _ in 0..n_workers {
        let job_rx = job_rx.clone();
        let options = Arc::clone(&options);
        let progress = Arc::clone(&progress);
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            while let Ok(path) = job_rx.recv() {
                if progress.cancelled() {
                    break;
                }
                match process_one(&options, &path, &progress) {
                    Ok(None) => break,
                    Ok(Some(target)) => {
                        tracing::info!(target: "app", from = %path.display(), to = %target.display(), "пакет: файл экспортирован");
                        progress.ok_count.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(err) => {
                        tracing::warn!(target: "app", path = %path.display(), error = %format_args!("{err:#}"), "пакет: файл пропущен");
                        progress.first_error.get_or_init(|| {
                            let name = path.file_name().unwrap_or(path.as_os_str());
                            format!("{}: {err:#}", name.to_string_lossy())
                        });
                        progress.failed_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
                progress.done.fetch_add(1, Ordering::Relaxed);
                // Progress is cumulative. A stalled UI must not hold workers
                // in send() when cancellation arrives with a full channel.
                if let Err(crossbeam_channel::TrySendError::Disconnected(_)) =
                    tx.try_send(BatchEvent::FileDone)
                {
                    break;
                }
            }
        }));
    }

    // The dispatcher must wake if every worker exits during a blocked send.
    drop(job_rx);
    // Раздача заданий: отмена проверяется до отправки каждого файла.
    for f in files {
        if progress.cancelled() {
            break;
        }
        if job_tx.send(f).is_err() {
            break;
        }
    }
    drop(job_tx);

    // Итог, в отличие от уведомлений о прогрессе, пропускать нельзя.
    for h in handles {
        let _ = h.join();
    }
    tracing::info!(
        target: "app",
        total = progress.total,
        ok = progress.ok_count.load(Ordering::Relaxed),
        failed = progress.failed_count.load(Ordering::Relaxed),
        "пакет завершён"
    );
    let _ = tx.send(BatchEvent::Finished {
        ok: progress.ok_count.load(Ordering::Relaxed),
        failed: progress.failed_count.load(Ordering::Relaxed),
        cancelled: progress.cancelled(),
    });
}

/// Обработать один файл: декод → ресайз → экспорт с коррекцией → запись.
/// Отмена до публикации не учитывается как успех или ошибка.
fn reject_multipage_input(img: &crate::render::image_pass::DecodedImage) -> anyhow::Result<()> {
    anyhow::ensure!(
        !img.is_readonly_document(),
        "Read-only documents must be exported one page at a time"
    );
    Ok(())
}

fn process_one(
    options: &BatchOptions,
    path: &Path,
    progress: &BatchProgress,
) -> anyhow::Result<Option<PathBuf>> {
    let img = crate::render::image_pass::decode_image_file(path)?;
    reject_multipage_input(&img)?;
    anyhow::ensure!(
        img.meta.animation_delay.is_none(),
        "Для анимации выберите «Сохранить кадр» в окне просмотра"
    );
    let version = img
        .file_version
        .ok_or_else(|| anyhow::anyhow!("не удалось проверить версию исходника"))?;
    if progress.cancelled() {
        return Ok(None);
    }
    let (mut w, mut h) = (img.width, img.height);

    // Ресайз (если нужен) возвращает собственный буфер; без ресайза
    // экспортируем прямо из Arc (нулевой копии).
    let (resize_w, resize_h) = match options.resize {
        BatchResize::None => (w, h),
        BatchResize::LongSide(long) => {
            let long = long.max(1);
            let scale = long as f32 / w.max(h) as f32;
            if (scale - 1.0).abs() < f32::EPSILON || scale > 1.0 {
                // Длинная сторона уже не превышает лимит — не увеличиваем.
                (w, h)
            } else {
                (
                    ((w as f32 * scale).round() as u32).max(1),
                    ((h as f32 * scale).round() as u32).max(1),
                )
            }
        }
        BatchResize::Fixed(fw, fh) => (fw.max(1), fh.max(1)),
    };
    let mut resized: Option<Pixels> = None;
    if (resize_w, resize_h) != (w, h) {
        resized = Some(resize_pixels(
            &img.pixels,
            w,
            h,
            resize_w,
            resize_h,
            ResizeMethod::Lanczos3,
        )?);
        w = resize_w;
        h = resize_h;
    }
    let pixels: &Pixels = resized.as_ref().unwrap_or(&img.pixels);

    let (color, straighten, straighten_auto) = match &options.correction {
        Some(c) => (c.color, c.straighten, c.straighten_auto),
        None => (ColorAdjustment::default(), 0.0, true),
    };
    let bytes = export_pixels(
        pixels,
        w,
        h,
        crate::render::image_edit::Orientation::default(),
        None, // кроп в пакете не применяется (только коррекция/ресайз)
        color,
        options.format,
        options.quality,
        straighten,
        straighten_auto,
    )?;

    if progress.cancelled() {
        return Ok(None);
    }
    publish_unique(options, path, version, &bytes, progress)
}

/// Целевой путь: out_dir/<stem><suffix>.<ext>, коллизии — « (2)», « (3)».
/// Исходники не перезаписываются: имя, совпадающее с исходником, тоже
/// считается коллизией.
fn publish_unique(
    options: &BatchOptions,
    src: &Path,
    version: FileVersion,
    bytes: &[u8],
    progress: &BatchProgress,
) -> anyhow::Result<Option<PathBuf>> {
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    let ext = options.format.extension();
    let base = format!("{stem}{}", options.suffix);
    anyhow::ensure!(
        crate::files::valid_file_name(&format!("{base}.{ext}")),
        "недопустимый суффикс"
    );
    std::fs::create_dir_all(&options.out_dir)?;
    let mut target = options.out_dir.join(format!("{base}.{ext}"));
    let mut stage = crate::files::StagedFile::bytes(&target, bytes)?;
    for n in 2u64.. {
        // Cancellation can arrive during write/sync or a run of name collisions.
        if progress.cancelled() {
            return Ok(None);
        }
        version.verify(src)?;
        if progress.cancelled() {
            return Ok(None);
        }
        match stage.publish_new(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                target = options.out_dir.join(format!("{base} ({n}).{ext}"));
            }
            result => {
                result?;
                return Ok(Some(target));
            }
        }
    }
    anyhow::bail!("нет свободного имени")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_rejects_multipage_but_allows_single_page() {
        use crate::render::image_pass::{DecodedImage, TiffPage};
        let mut img = DecodedImage::default();
        assert!(reject_multipage_input(&img).is_ok());
        img.meta.tiff_page = Some(TiffPage { index: 0, count: 1 });
        assert!(reject_multipage_input(&img).is_ok());
        img.meta.tiff_page = Some(TiffPage { index: 0, count: 2 });
        assert!(reject_multipage_input(&img).is_err());
        img.meta.tiff_page = None;
        img.meta.archive_page = Some(crate::archive::ArchivePage {
            index: 0,
            count: 1,
            ordinal: 0,
            name: "page.png".into(),
            crc32: 0,
            compressed_size: 1,
            uncompressed_size: 1,
        });
        assert!(reject_multipage_input(&img).is_err());
    }

    fn opts(files: Vec<PathBuf>, out: PathBuf) -> BatchOptions {
        BatchOptions {
            files,
            correction: None,
            resize: BatchResize::None,
            format: ExportFormat::Png,
            quality: 90,
            out_dir: out,
            suffix: "_edited".into(),
        }
    }

    /// Маленький PNG-файл на диске (zune декодирует).
    fn tiny_png(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        // 2×2 красный PNG, собран zune-image (кодер включён через export).
        let png = crate::render::image_edit::export_pixels(
            &Pixels::U8(vec![
                255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
            ]),
            2,
            2,
            crate::render::image_edit::Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Png,
            90,
            0.0,
            true,
        )
        .unwrap();
        std::fs::write(&path, png).unwrap();
        path
    }

    /// Целевые имена: суффикс + расширение формата, коллизии « (2)».
    #[test]
    fn unique_target_suffix_and_collisions() {
        let dir = crate::files::test_dir();
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let options = opts(vec![], out.clone());
        let src = dir.join("photo.jpg");
        std::fs::write(&src, b"x").unwrap();

        let progress = BatchProgress::new(3);
        let version = FileVersion::read(&src).unwrap();
        let publish = || {
            publish_unique(&options, &src, version, b"data", &progress)
                .unwrap()
                .unwrap()
        };
        let t1 = publish();
        assert_eq!(t1.file_name().unwrap(), "photo_edited.png");
        let t2 = publish();
        assert_eq!(t2.file_name().unwrap(), "photo_edited (2).png");
        let t3 = publish();
        assert_eq!(t3.file_name().unwrap(), "photo_edited (3).png");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cancelled_batch_drops_staged_output_before_publication() {
        let dir = crate::files::test_dir();
        let src = tiny_png(&dir, "фото.png");
        let before = std::fs::read(&src).unwrap();
        let options = opts(vec![], dir.clone());
        let progress = BatchProgress::new(1);
        progress.cancel.store(true, Ordering::Relaxed);
        assert!(
            publish_unique(
                &options,
                &src,
                FileVersion::read(&src).unwrap(),
                b"encoded",
                &progress
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(std::fs::read(&src).unwrap(), before);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changed_source_discards_staged_output() {
        let dir = crate::files::test_dir();
        let src = tiny_png(&dir, "фото.png");
        let version = FileVersion::read(&src).unwrap();
        let options = opts(vec![], dir.clone());
        std::fs::write(&src, b"changed").unwrap();
        let progress = BatchProgress::new(1);
        assert!(publish_unique(&options, &src, version, b"old", &progress).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), b"changed");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn full_progress_channel_does_not_block_workers() {
        let dir = crate::files::test_dir();
        let options = opts(vec![dir.join("missing.png"); 32], dir.clone());
        let progress = Arc::new(BatchProgress::new(32));
        let worker_progress = Arc::clone(&progress);
        let (tx, rx) = crossbeam_channel::bounded(1);
        let batch = std::thread::spawn(move || run(options, worker_progress, tx));
        // Leave the only slot occupied until all files have been processed.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while progress.done.load(Ordering::Relaxed) < 32 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let done = progress.done.load(Ordering::Relaxed);
        let last = rx.iter().last();
        batch.join().unwrap();
        assert_eq!(done, 32);
        assert!(matches!(
            last,
            Some(BatchEvent::Finished { failed: 32, .. })
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_source_reports_name_and_continues() {
        let dir = crate::files::test_dir();
        let good = tiny_png(&dir, "фото.png");
        let progress = Arc::new(BatchProgress::new(2));
        let (tx, rx) = crossbeam_channel::bounded(3);
        run(
            opts(vec![dir.join("нет.png"), good], dir.clone()),
            Arc::clone(&progress),
            tx,
        );
        assert!(matches!(
            rx.try_iter().last(),
            Some(BatchEvent::Finished {
                ok: 1,
                failed: 1,
                cancelled: false
            })
        ));
        assert!(progress.first_error.get().unwrap().starts_with("нет.png: "));
        assert!(dir.join("фото_edited.png").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_duplicate_stems_preserve_every_output_and_source() {
        let dir = crate::files::test_dir();
        let mut options = opts(vec![], dir.clone());
        options.suffix.clear();
        let src = dir.join("a.png");
        std::fs::write(&src, b"original").unwrap();
        let progress = &BatchProgress::new(8);
        let version = FileVersion::read(&src).unwrap();
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0u8..8)
                .map(|id| {
                    let opts = &options;
                    let path = &src;
                    scope.spawn(move || {
                        (
                            id,
                            publish_unique(opts, path, version, &[id], progress)
                                .unwrap()
                                .unwrap(),
                        )
                    })
                })
                .collect();
            for job in jobs {
                let (id, output) = job.join().unwrap();
                assert_eq!(std::fs::read(output).unwrap(), [id]);
            }
        });
        assert_eq!(std::fs::read(&src).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 9);
        options.suffix = "/../outside".into();
        assert!(publish_unique(&options, &src, version, b"bad", progress).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Правила ресайза: длинная сторона уменьшает пропорционально, апскейл
    /// запрещён, фикс задаёт точный размер.
    #[test]
    fn resize_rules() {
        let dims = |resize: BatchResize, w: u32, h: u32| -> (u32, u32) {
            match resize {
                BatchResize::None => (w, h),
                BatchResize::LongSide(long) => {
                    let scale = long as f32 / w.max(h) as f32;
                    if (scale - 1.0).abs() < f32::EPSILON || scale > 1.0 {
                        (w, h)
                    } else {
                        (
                            ((w as f32 * scale).round() as u32).max(1),
                            ((h as f32 * scale).round() as u32).max(1),
                        )
                    }
                }
                BatchResize::Fixed(fw, fh) => (fw.max(1), fh.max(1)),
            }
        };
        // 4000×2000, лимит 2000 → 2000×1000.
        assert_eq!(dims(BatchResize::LongSide(2000), 4000, 2000), (2000, 1000));
        // Портрет 2000×4000 → 1000×2000 (длинная сторона = высота).
        assert_eq!(dims(BatchResize::LongSide(2000), 2000, 4000), (1000, 2000));
        // Уже меньше лимита — без увеличения.
        assert_eq!(dims(BatchResize::LongSide(4000), 2000, 1000), (2000, 1000));
        // Ровно лимит — без изменений.
        assert_eq!(dims(BatchResize::LongSide(2000), 2000, 1000), (2000, 1000));
        // Фиксированный размер — как задан.
        assert_eq!(dims(BatchResize::Fixed(640, 480), 4000, 2000), (640, 480));
        // None — без изменений.
        assert_eq!(dims(BatchResize::None, 4000, 2000), (4000, 2000));
    }

    /// Полный прогон пакета: 2 файла экспортированы в out_dir с суффиксом,
    /// прогресс дошёл до total, Finished без отмены; исходники на месте.
    #[test]
    fn batch_run_exports_all_files() {
        let dir = crate::files::test_dir();
        let out = dir.join("out");
        std::fs::create_dir_all(&dir).unwrap();
        let a = tiny_png(&dir, "a.png");
        let b = tiny_png(&dir, "b.png");

        let progress = Arc::new(BatchProgress::new(2));
        let (tx, rx) = crossbeam_channel::bounded::<BatchEvent>(16);
        run(
            opts(vec![a.clone(), b.clone()], out.clone()),
            Arc::clone(&progress),
            tx,
        );

        let mut finished = None;
        while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(10)) {
            if let BatchEvent::Finished { ok, cancelled, .. } = ev {
                finished = Some((ok, cancelled));
            }
        }
        let (ok, cancelled) = finished.expect("Finished получен");
        assert_eq!((ok, cancelled), (2, false));
        assert_eq!(progress.done.load(Ordering::Relaxed), 2);
        assert!(out.join("a_edited.png").exists());
        assert!(out.join("b_edited.png").exists());
        // Исходники не тронуты.
        assert!(a.exists() && b.exists());
        // Экспорт — валидный PNG с размером источника.
        let decoded =
            crate::render::image_pass::decode_image_file(&out.join("a_edited.png")).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Отмена: флаг взводится до запуска — файлов не появляется.
    #[test]
    fn batch_run_cancelled_skips_work() {
        let dir = crate::files::test_dir();
        let out = dir.join("out");
        std::fs::create_dir_all(&dir).unwrap();
        let a = tiny_png(&dir, "a.png");

        let progress = Arc::new(BatchProgress::new(1));
        progress.cancel.store(true, Ordering::Relaxed);
        let (tx, rx) = crossbeam_channel::bounded::<BatchEvent>(16);
        run(opts(vec![a], out.clone()), Arc::clone(&progress), tx);
        while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(10)) {
            if let BatchEvent::Finished { cancelled, .. } = ev {
                assert!(cancelled);
            }
        }
        assert!(
            !out.join("a_edited.png").exists(),
            "отменённый файл не экспортирован"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ресайз пакета: LongSide уменьшает результат.
    #[test]
    fn batch_run_with_resize() {
        let dir = crate::files::test_dir();
        let out = dir.join("out");
        std::fs::create_dir_all(&dir).unwrap();
        // 8×4 источник.
        let png = crate::render::image_edit::export_pixels(
            &Pixels::U8(vec![128; 8 * 4 * 4]),
            8,
            4,
            crate::render::image_edit::Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Png,
            90,
            0.0,
            true,
        )
        .unwrap();
        let src = dir.join("big.png");
        std::fs::write(&src, &png).unwrap();

        let mut options = opts(vec![src], out.clone());
        options.resize = BatchResize::LongSide(4);
        let progress = Arc::new(BatchProgress::new(1));
        let (tx, rx) = crossbeam_channel::bounded::<BatchEvent>(16);
        run(options, Arc::clone(&progress), tx);
        while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(10)) {
            if let BatchEvent::Finished { ok, .. } = ev {
                assert_eq!(ok, 1);
            }
        }
        let decoded =
            crate::render::image_pass::decode_image_file(&out.join("big_edited.png")).unwrap();
        assert_eq!(
            (decoded.width, decoded.height),
            (4, 2),
            "пропорции сохранены"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
