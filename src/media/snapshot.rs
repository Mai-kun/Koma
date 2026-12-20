//! Снимок кадра видео (F12 / кнопка «Снимок кадра» / пункт контекстного
//! меню): текущий `AVFrame` в родном разрешении конвертируется через
//! `libswscale` в RGBA8 (строго в фоновом потоке — инвариант AGENT.md №3),
//! с применением текущих кропа/поворота/отражения/цветокоррекции (та же
//! математика, что у GPU-предпросмотра: [`ColorAdjustment::transform_rgb`]),
//! и сохраняется в PNG рядом с видео (фолбэк — папка Изображений). PNG
//! дополнительно копируется в буфер обмена.
//!
//! UI/окно не затрагивается: кадр захватывается в UI-потоке через
//! `av_frame_ref` (дёшево, без декодирования), а вся конверсия и запись на
//! диск выполняются в выделенном потоке.

use std::io::Write;
use std::path::{Path, PathBuf};

use ffmpeg_sys_next as av;

use crate::media::ffmpeg_lazy::ffi;
use crate::render::image_edit::ColorAdjustment;
use crate::video_tools::FrameRect;

/// Флаги конверсии sws: тот же размер — важна только конверсия формата.
const SWS_FLAGS: i32 = av::SwsFlags::SWS_BILINEAR as i32;

/// Задание снимка: захваченный кадр + текущие правки (снимок копии).
pub struct SnapshotJob {
    /// Ref'нутая копия показанного кадра (планы валидны в потоке-владельце).
    pub frame: ffi::AvFrame,
    /// Кроп в пикселях исходного кадра (None — весь кадр).
    pub crop: Option<FrameRect>,
    /// Итоговые четверти поворота (метаданные + пользовательские, CW).
    pub quarters: u8,
    /// Отражение по горизонтали (в пространстве отображения).
    pub flip_h: bool,
    /// Отражение по вертикали (в пространстве отображения).
    pub flip_v: bool,
    /// Цветокоррекция (нейтральная — пропуск на CPU).
    pub color: ColorAdjustment,
    /// Базовое имя файла снимка (stem видео + время).
    pub file_name: String,
}

/// Конверсия кадра в RGBA8 с правками. Возвращает готовый PNG.
///
/// # Safety
/// `job.frame` — валидный декодированный кадр (av_frame_ref в UI-потоке);
/// вызов выполняется в потоке, куда кадр перемещён (единственный владелец).
pub unsafe fn render_snapshot_png(job: &SnapshotJob) -> anyhow::Result<Vec<u8>> {
    unsafe {
        let f = &*job.frame.as_ptr();
        let pixfmt_i = f.format;
        let Some(pixfmt) = crate::render::video_pass::pixfmt_from_int(pixfmt_i) else {
            anyhow::bail!("неподдержанный пиксельный формат ({pixfmt_i})");
        };
        let Some(layout) = crate::render::video_pass::layout_for(pixfmt) else {
            anyhow::bail!("пиксельный формат {pixfmt_i} не поддержан снимком");
        };

        let (src_w, src_h) = (f.width.max(0) as u32, f.height.max(0) as u32);
        anyhow::ensure!(src_w > 0 && src_h > 0, "кадр нулевого размера");

        // Кроп: пиксели исходника, кламп в кадр (чётные для хромы не
        // требуются — sws масштабирует планы по сдвигу компоненты).
        let crop = job.crop.map(|c| FrameRect {
            x0: c.x0.clamp(0.0, src_w as f32),
            y0: c.y0.clamp(0.0, src_h as f32),
            x1: c.x1.clamp(0.0, src_w as f32),
            y1: c.y1.clamp(0.0, src_h as f32),
        });
        let (cx0, cy0, cx1, cy1) = match &crop {
            Some(c) => (c.x0 as u32, c.y0 as u32, c.x1 as u32, c.y1 as u32),
            None => (0, 0, src_w, src_h),
        };
        anyhow::ensure!(cx1 > cx0 && cy1 > cy0, "пустой кроп снимка");
        let (dst_w, dst_h) = (cx1 - cx0, cy1 - cy0);

        // Смещения планов: хрома — половина координат (по сдвигу плана).
        let mut src_data: [*const u8; 4] = [core::ptr::null(); 4];
        let mut src_stride: [i32; 4] = [0; 4];
        for (i, spec) in layout.planes.iter().enumerate() {
            anyhow::ensure!(!f.data[i].is_null() && f.linesize[i] > 0, "пустой план {i}");
            let px = cx0 >> spec.w_shift;
            let py = cy0 >> spec.h_shift;
            // SAFETY: смещение внутри плана (py < h плана, linesize валиден).
            src_data[i] = f.data[i].add(py as usize * f.linesize[i] as usize + px as usize);
            src_stride[i] = f.linesize[i];
        }

        // Выход RGBA8: строка dst_w*4, без паддинга.
        let mut rgba: Vec<u8> = vec![0; dst_w as usize * dst_h as usize * 4];
        let dst_data: [*mut u8; 4] = [
            rgba.as_mut_ptr(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        ];
        let dst_stride: [i32; 4] = [(dst_w * 4) as i32, 0, 0, 0];

        // sws: конверсия кропа в RGBA8 родного разрешения.
        let sws = av::sws_getContext(
            dst_w as i32,
            dst_h as i32,
            pixfmt,
            dst_w as i32,
            dst_h as i32,
            av::AVPixelFormat::AV_PIX_FMT_RGBA,
            SWS_FLAGS,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null(),
        );
        anyhow::ensure!(!sws.is_null(), "sws_getContext вернул NULL");
        let out_h = av::sws_scale(
            sws,
            src_data.as_ptr(),
            src_stride.as_ptr(),
            0,
            dst_h as i32,
            dst_data.as_ptr(),
            dst_stride.as_ptr(),
        );
        av::sws_freeContext(sws);
        anyhow::ensure!(
            out_h == dst_h as i32,
            "sws_scale отработал {out_h} из {dst_h} строк"
        );

        // Ориентация: поворот CW на четверти + отражения отображения.
        let mut rgba = apply_orientation(rgba, dst_w, dst_h, job.quarters, job.flip_h, job.flip_v);
        let (out_w, out_h_u) = if job.quarters % 2 == 1 {
            (dst_h, dst_w)
        } else {
            (dst_w, dst_h)
        };

        // Цветокоррекция — та же математика, что у предпросмотра и
        // экспорта изображений (без виньетки).
        if job.color != ColorAdjustment::default() {
            for px in rgba.as_chunks_mut::<4>().0 {
                let c = [
                    px[0] as f32 / 255.0,
                    px[1] as f32 / 255.0,
                    px[2] as f32 / 255.0,
                ];
                let t = job.color.transform_rgb(c, 1.0);
                px[0] = (t[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                px[1] = (t[1].clamp(0.0, 1.0) * 255.0).round() as u8;
                px[2] = (t[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }

        // PNG (zune-image — как у диагностических дамп).
        let img = zune_image::image::Image::from_u8(
            &rgba,
            out_w as usize,
            out_h_u as usize,
            zune_core::colorspace::ColorSpace::RGBA,
        );
        let mut png: Vec<u8> = Vec::new();
        {
            use zune_image::traits::EncoderTrait;
            let mut enc = zune_image::codecs::png::PngEncoder::new();
            enc.encode(&img, &mut png)
                .map_err(|e| anyhow::anyhow!("кодирование PNG: {e}"))?;
        }
        Ok(png)
    }
}

/// Ориентация RGBA8-буфера: поворот CW на `quarters` четверти, затем
/// отражения отображения (flip_h — зеркало по x, flip_v — по y).
/// Порядок соответствует `flip(R(q)(frame))` — как в `crop_to_frame`.
fn apply_orientation(
    rgba: Vec<u8>,
    w: u32,
    h: u32,
    quarters: u8,
    flip_h: bool,
    flip_v: bool,
) -> Vec<u8> {
    let q = quarters % 4;
    let (mut w, mut h) = (w, h);
    let mut buf = rgba;
    for _ in 0..q {
        buf = rotate_cw(buf, w, h);
        core::mem::swap(&mut w, &mut h);
    }
    if flip_h {
        buf = mirror_x(&buf, w, h);
    }
    if flip_v {
        buf = mirror_y(&buf, w, h);
    }
    buf
}

/// Поворот на 90° CW: dst(x', y') = src(x, y), где x' = h-1-y, y' = x.
fn rotate_cw(rgba: Vec<u8>, w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; rgba.len()];
    for y in 0..h {
        for x in 0..w {
            let dst_x = h - 1 - y;
            let dst_y = x;
            let src = (y * w + x) * 4;
            let dst = (dst_y * h + dst_x) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    out
}

/// Зеркало по горизонтали (x → w-1-x).
fn mirror_x(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; rgba.len()];
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst = (y * w + (w - 1 - x)) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    out
}

/// Зеркало по вертикали (y → h-1-y).
fn mirror_y(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; rgba.len()];
    for y in 0..h {
        let dst_y = h - 1 - y;
        let (src, dst) = (y * w * 4, dst_y * w * 4);
        out[dst..dst + w * 4].copy_from_slice(&rgba[src..src + w * 4]);
    }
    out
}

/// Текущее время «ЧЧ-ММ-СС» (локальное на Unix; иначе UTC).
fn now_hms() -> String {
    #[cfg(unix)]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // SAFETY: localtime_r с валидным time_t и буфером (POSIX).
        let mut tm: libc::tm = unsafe { core::mem::zeroed() };
        let t = secs as libc::time_t;
        let ok = unsafe { libc::localtime_r(&t, &mut tm) };
        if !ok.is_null() {
            let (h, m, s) = (tm.tm_hour, tm.tm_min, tm.tm_sec);
            return format!("{h:02}-{m:02}-{s:02}");
        }
    }
    // Фолбэк: UTC-время из эпохи (не-Unix платформы).
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let day_secs = secs % 86_400;
    format!(
        "{:02}-{:02}-{:02}",
        day_secs / 3600,
        (day_secs % 3600) / 60,
        day_secs % 60
    )
}

/// Готовое имя файла снимка: `<видео>_<ЧЧ-ММ-СС>.png`.
pub fn snapshot_file_name(video_path: Option<&Path>) -> String {
    let base = video_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("frame")
        .to_string();
    format!("{base}_{}.png", now_hms())
}

/// Папка сохранения снимка: рядом с видео (если папка существует и
/// записываема по факту записи), фолбэк — стандартные папки изображений,
/// затем временная папка ОС. Запись выполняет вызывающий код; здесь только
/// порядок кандидатов.
pub fn snapshot_dirs(video_path: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(p) = video_path
        && let Some(dir) = p.parent()
        && !dir.as_os_str().is_empty()
    {
        dirs.push(dir.to_path_buf());
    }
    if let Ok(xdg) = std::env::var("XDG_PICTURES_DIR")
        && !xdg.trim().is_empty()
    {
        dirs.push(PathBuf::from(xdg));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join("Изображения"));
        dirs.push(home.join("Pictures"));
        dirs.push(home.clone());
    }
    dirs.push(std::env::temp_dir());
    dirs
}

/// Записать PNG в первую доступную папку (запись = проверка записываемости).
/// Возвращает путь к файлу.
pub fn write_png(png: &[u8], file_name: &str, dirs: &[PathBuf]) -> std::io::Result<PathBuf> {
    for dir in dirs {
        let path = dir.join(file_name);
        match std::fs::File::create(&path) {
            Ok(mut f) => {
                f.write_all(png)?;
                return Ok(path);
            }
            // Отсутствие папки — нормальный фолбэк (следующий кандидат).
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other("нет доступной папки для снимка"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ориентация RGBA 2×1 (пиксель A слева, B справа):
    /// q=1 (CW) → столбик 1×2, левый конец полоски уходит наверх (A сверху).
    #[test]
    fn orientation_rotate_cw() {
        let px = |r: u8, g: u8, b: u8| vec![r, g, b, 255];
        let mut buf = px(1, 0, 0);
        buf.extend(px(0, 1, 0));
        let out = apply_orientation(buf, 2, 1, 1, false, false);
        assert_eq!(out.len(), 8);
        // Новые размеры 1×2: верх = бывший левый пиксель (CW), низ = правый.
        assert_eq!(&out[0..4], &[1, 0, 0, 255]);
        assert_eq!(&out[4..8], &[0, 1, 0, 255]);
    }

    /// Отражения: зеркало по x меняет пиксели местами, по y — то же для
    /// однострочного буфера (но через нижнюю строку — для 1×2).
    #[test]
    fn orientation_mirrors() {
        let mut buf = vec![1u8, 0, 0, 255, 0, 1, 0, 255];
        let out = apply_orientation(buf.clone(), 2, 1, 0, true, false);
        assert_eq!(&out[0..4], &[0, 1, 0, 255], "flip_h меняет порядок по x");
        let out = apply_orientation(buf.clone(), 1, 2, 0, false, true);
        assert_eq!(&out[0..4], &[0, 1, 0, 255], "flip_v меняет порядок по y");
        let _ = buf;
    }

    /// 180° = q=2: пиксели меняются местами (как flip_h+flip_v).
    #[test]
    fn orientation_180() {
        let buf = vec![10u8, 0, 0, 255, 20, 0, 0, 255];
        let out = apply_orientation(buf, 2, 1, 2, false, false);
        assert_eq!(out[0], 20);
        assert_eq!(out[4], 10);
    }

    /// Имя снимка: `<stem>_<ЧЧ-ММ-СС>.png` (суффикс времени — 8+2 символа).
    #[test]
    fn snapshot_name_format() {
        let name = snapshot_file_name(Some(Path::new("/media/clip.mkv")));
        assert!(
            name.starts_with("clip_") && name.ends_with(".png"),
            "{name}"
        );
        let suffix = name.trim_start_matches("clip_").trim_end_matches(".png");
        assert_eq!(suffix.len(), 8, "ЧЧ-ММ-СС: {suffix}");
        assert_eq!(suffix.matches('-').count(), 2);
        assert_eq!(snapshot_file_name(None), format!("frame_{}.png", suffix));
    }

    /// Папки сохранения: рядом с видео первыми, «Изображения» и temp —
    /// фолбэками; запись идёт в первую записываемую.
    #[test]
    fn snapshot_dirs_order_and_write() {
        let dirs = snapshot_dirs(Some(Path::new("/media/clip.mkv")));
        assert_eq!(dirs[0], Path::new("/media"));
        assert!(dirs.contains(&std::env::temp_dir()));

        // Запись: temp всегда доступна — файл создаётся там, если первые
        // кандидаты недоступны.
        let name = format!("koma-snap-test-{}.png", std::process::id());
        let mut cand = vec![PathBuf::from("/nonexistent-dir-xyz")];
        cand.push(std::env::temp_dir());
        let path = write_png(b"png", &name, &cand).expect("запись снимка");
        assert_eq!(path.parent(), Some(std::env::temp_dir().as_path()));
        std::fs::remove_file(&path).ok();
    }
}

#[cfg(test)]
mod integration {
    use super::*;

    /// Интеграционный тест снимка (как koma_decoder_monotonic — с реальным
    /// FFmpeg): первый кадр `KOMA_REPRO_FILE` конвертируется в RGBA8,
    /// ориентируется, корректируется и кодируется в PNG родного разрешения.
    /// Прогон: `cargo test -- --ignored snapshot_first_frame -- --nocapture`
    #[test]
    #[ignore]
    fn snapshot_first_frame() {
        use crate::{
            media::video_dec::VideoSession, render::image_edit::ColorAdjustment, video_tools,
        };
        let path =
            std::env::var("KOMA_REPRO_FILE").unwrap_or_else(|_| "/tmp/koma-video/test.mp4".into());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let mut session = VideoSession::open(
            std::path::Path::new(&path),
            48_000,
            crate::media::video_dec::VideoOpenOptions {
                hwaccel: false,
                ..Default::default()
            },
        )
        .expect("видео-сессия");
        // Первый кадр из очереди (конвейер декодирует без часов).
        let frame = loop {
            match session
                .frame_rx
                .recv_timeout(std::time::Duration::from_secs(5))
            {
                Ok(crate::media::video_dec::FrameMsg::Frame(f)) => break f,
                Ok(crate::media::video_dec::FrameMsg::Eof) => panic!("EOF до первого кадра"),
                Err(err) => panic!("кадр не получен: {err}"),
            }
        };
        // Кроп 1/4 кадра + поворот 90° CW + умеренная цветокоррекция.
        let (w, h) = {
            // SAFETY: валидный декодированный кадр.
            let f = unsafe { &*frame.frame.as_ptr() };
            (f.width.max(0) as u32, f.height.max(0) as u32)
        };
        let crop = Some(video_tools::crop_to_frame(
            video_tools::CropRect::new(0.0, 0.0, 0.5, 1.0),
            1,
            false,
            false,
            w,
            h,
        ));
        let color = ColorAdjustment {
            brightness: 0.05,
            saturation: 1.2,
            ..Default::default()
        };
        let job = SnapshotJob {
            frame: frame.frame,
            crop,
            quarters: 1,
            flip_h: false,
            flip_v: false,
            color,
            file_name: "koma-snapshot-test.png".into(),
        };
        // SAFETY: job.frame перемещён в этот поток (единственный владелец).
        let png = unsafe { render_snapshot_png(&job) }.expect("снимок");
        assert!(png.len() > 1000, "PNG подозрительно мал: {}", png.len());
        // PNG-сигнатура.
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // Размер снимка = кроп (w/2 × h), повёрнутый на 90° → (h/2 × w).
        let (iw, ih) = png_dimensions(&png);
        let (ew, eh) = if crop.is_some() { (h / 2, w) } else { (h, w) };
        assert_eq!((iw, ih), (ew, eh), "размеры PNG после кропа+поворота");
    }

    /// Размеры IHDR PNG (без зависимостей).
    fn png_dimensions(png: &[u8]) -> (u32, u32) {
        assert!(png.len() > 24);
        let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        (be(&png[16..20]), be(&png[20..24]))
    }
}
