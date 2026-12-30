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

use std::path::{Path, PathBuf};

use ffmpeg_sys_next as av;

use crate::files::{StagedFile, valid_file_name};
use crate::media::ffmpeg_lazy::ffi;
use crate::render::image_edit::ColorAdjustment;
use crate::render::video_pass::{MinimapCapture, full_range, pixfmt_from_int, source_matrix};
use crate::video_tools::FrameRect;

// libswscale/swscale.h: макрос в FFmpeg 7, вариант SwsFlags в FFmpeg 8.
const SWS_BILINEAR: i32 = 1 << 1;

struct Scaler(*mut av::SwsContext);

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: единственный владелец, sws_freeContext принимает и NULL.
        unsafe { av::sws_freeContext(self.0) };
    }
}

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

/// # Safety
/// Планы кадра валидны и остаются неизменными во время конверсии.
unsafe fn scale_rgba(frame: &ffi::AvFrame, w: usize, h: usize) -> anyhow::Result<(Vec<u8>, usize)> {
    use av::AVColorSpace as S;

    // SAFETY: кадр жив на протяжении sws_scale, буфер RGBA выделен под все строки.
    unsafe {
        let f = &*frame.as_ptr();
        let pixfmt_i = f.format;
        let Some(pixfmt) = pixfmt_from_int(pixfmt_i) else {
            anyhow::bail!("неподдержанный пиксельный формат ({pixfmt_i})");
        };
        anyhow::ensure!(f.width > 0 && f.height > 0, "кадр нулевого размера");
        let planes = av::av_pix_fmt_count_planes(pixfmt);
        anyhow::ensure!((1..=4).contains(&planes), "неверное число планов: {planes}");
        for i in 0..planes as usize {
            let min_pitch = av::av_image_get_linesize(pixfmt, f.width, i as i32);
            anyhow::ensure!(
                !f.data[i].is_null()
                    && min_pitch > 0
                    && f.linesize[i]
                        .checked_abs()
                        .is_some_and(|pitch| pitch >= min_pitch),
                "неверный шаг или пустой план {i}"
            );
        }

        anyhow::ensure!(w > 0 && h > 0, "пустой размер снимка");
        let dst_w = i32::try_from(w)?;
        let dst_h = i32::try_from(h)?;

        let sws = Scaler(av::sws_getContext(
            f.width,
            f.height,
            pixfmt,
            dst_w,
            dst_h,
            av::AVPixelFormat::AV_PIX_FMT_RGBA,
            SWS_BILINEAR,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null(),
        ));
        anyhow::ensure!(!sws.0.is_null(), "sws_getContext вернул NULL");

        // swscale учитывает матрицу и диапазон. ICC и HDR-тонмаппинг остаются
        // в GPU-пути. Для BT.2020 CL доступно лишь приближение через NCL.
        let matrix = source_matrix(f, pixfmt);
        if matrix != S::AVCOL_SPC_RGB {
            let cs = match matrix {
                S::AVCOL_SPC_BT709 => av::SWS_CS_ITU709,
                S::AVCOL_SPC_SMPTE240M => av::SWS_CS_SMPTE240M,
                S::AVCOL_SPC_BT2020_NCL | S::AVCOL_SPC_BT2020_CL => av::SWS_CS_BT2020,
                _ => av::SWS_CS_ITU601,
            };
            let coeffs = av::sws_getCoefficients(cs);
            anyhow::ensure!(!coeffs.is_null(), "sws_getCoefficients вернул NULL");
            let src_range = i32::from(full_range(f, pixfmt));
            // Выход RGBA полного диапазона, контраст и насыщенность 1.0 в 16.16.
            let code = av::sws_setColorspaceDetails(
                sws.0,
                coeffs,
                src_range,
                coeffs,
                1,
                0,
                1 << 16,
                1 << 16,
            );
            anyhow::ensure!(code >= 0, "sws_setColorspaceDetails: {code}");
        }

        let stride = w
            .checked_mul(4)
            .and_then(|n| n.checked_next_multiple_of(32))
            .ok_or_else(|| anyhow::anyhow!("слишком широкая строка RGBA"))?;
        let dst_stride = [i32::try_from(stride)?, 0, 0, 0];
        let len = stride
            .checked_mul(h)
            .ok_or_else(|| anyhow::anyhow!("слишком большой кадр RGBA"))?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(len)?;
        rgba.resize(len, 0u8);
        let mut dst_data = [core::ptr::null_mut(); 4];
        dst_data[0] = rgba.as_mut_ptr();
        let src_data = f.data.map(|p| p.cast_const());
        let out_h = av::sws_scale(
            sws.0,
            src_data.as_ptr(),
            f.linesize.as_ptr(),
            0,
            f.height,
            dst_data.as_ptr(),
            dst_stride.as_ptr(),
        );
        anyhow::ensure!(out_h == dst_h, "sws_scale отработал {out_h} из {h} строк");

        Ok((rgba, stride))
    }
}

// Crop after conversion to preserve chroma phase at odd offsets. The same
// in-place row packing also removes alignment padding from a miniature.
fn pack_rgba(rgba: &mut Vec<u8>, stride: usize, x0: usize, y0: usize, w: usize, h: usize) {
    let row_bytes = w * 4;
    if row_bytes != stride || y0 != 0 {
        for y in 0..h {
            let src = (y0 + y) * stride + x0 * 4;
            rgba.copy_within(src..src + row_bytes, y * row_bytes);
        }
    }
    rgba.truncate(row_bytes * h);
}

unsafe fn snapshot_rgba(
    frame: &ffi::AvFrame,
    crop: Option<FrameRect>,
) -> anyhow::Result<(Vec<u8>, u32, u32)> {
    // SAFETY: the capture owns a valid frame header and referenced planes.
    let f = unsafe { &*frame.as_ptr() };
    anyhow::ensure!(f.width > 0 && f.height > 0, "кадр нулевого размера");
    let (w, h) = (f.width as usize, f.height as usize);
    let (x0, y0, x1, y1) = crop.map_or((0, 0, w, h), |c| {
        (
            (c.x0 as usize).min(w),
            (c.y0 as usize).min(h),
            (c.x1 as usize).min(w),
            (c.y1 as usize).min(h),
        )
    });
    anyhow::ensure!(x1 > x0 && y1 > y0, "пустой кроп снимка");
    // SAFETY: unchanged native-size conversion for existing snapshots.
    let (mut rgba, stride) = unsafe { scale_rgba(frame, w, h) }?;
    pack_rgba(&mut rgba, stride, x0, y0, x1 - x0, y1 - y0);
    Ok((rgba, (x1 - x0) as u32, (y1 - y0) as u32))
}

fn minimap_dimensions(width: u32, height: u32, sar: f32, quarters: u8) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || !sar.is_finite() || sar <= 0.0 {
        return None;
    }
    let (mut w, mut h) = (f64::from(width) * f64::from(sar), f64::from(height));
    if quarters % 2 == 1 {
        core::mem::swap(&mut w, &mut h);
    }
    let fit = (256.0 / w).min(144.0 / h).min(1.0);
    Some((
        (w * fit).round().clamp(1.0, 256.0) as u32,
        (h * fit).round().clamp(1.0, 144.0) as u32,
    ))
}

/// Bounded, approximate SDR miniature of the *whole* current source frame.
/// Scale directly from its retained planes, then apply orientation/flip. No
/// crop, viewport zoom, display post-processing, file, or GPU readback.
pub(crate) fn render_minimap_rgba(capture: &MinimapCapture) -> anyhow::Result<(Vec<u8>, u32, u32)> {
    let key = &capture.key;
    let (width, height) = minimap_dimensions(key.width, key.height, key.sar, key.quarters)
        .ok_or_else(|| anyhow::anyhow!("Недоступен предпросмотр кадра"))?;
    let (w, h) = if key.quarters % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    // SAFETY: the job retains the AVFrame reference through this conversion.
    let (mut rgba, stride) = unsafe { scale_rgba(&capture.frame, w as usize, h as usize) }?;
    pack_rgba(&mut rgba, stride, 0, 0, w as usize, h as usize);
    let rgba = apply_orientation(rgba, w, h, key.quarters, key.flip_h, key.flip_v);
    Ok((rgba, width, height))
}

/// Конверсия кадра в RGBA8 с правками. Возвращает готовый PNG.
///
/// # Safety
/// `job.frame` — валидный декодированный кадр (av_frame_ref в UI-потоке);
/// вызов выполняется в потоке, куда кадр перемещён (единственный владелец).
pub unsafe fn render_snapshot_png(job: &SnapshotJob) -> anyhow::Result<Vec<u8>> {
    // SAFETY: кадр зафиксирован на время конверсии по контракту функции.
    unsafe {
        let (rgba, dst_w, dst_h) = snapshot_rgba(&job.frame, job.crop)?;

        // Ориентация: поворот CW на четверти + отражения отображения.
        let mut rgba = apply_orientation(rgba, dst_w, dst_h, job.quarters, job.flip_h, job.flip_v);
        let (out_w, out_h_u) = if job.quarters % 2 == 1 {
            (dst_h, dst_w)
        } else {
            (dst_w, dst_h)
        };

        // Apply the shared point operations in oriented output coordinates.
        // Display-space sharpening remains specific to the GPU preview.
        job.color.apply_u8(&mut rgba, out_w, out_h_u);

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

/// This is the live SDR framebuffer after GPU color processing. The GL
/// backbuffer alpha is not transparency in the saved media composition.
pub(crate) fn display_png(
    rx: crossbeam_channel::Receiver<crate::render::video_pass::DisplayPixels>,
) -> anyhow::Result<Vec<u8>> {
    use image::ImageEncoder;
    let (w, h, mut rgba) = rx
        .recv_timeout(crate::render::video_pass::DISPLAY_TIMEOUT)
        .map_err(|_| anyhow::anyhow!("Кадр изменился или не отрисован"))??;
    anyhow::ensure!(
        w > 0
            && h > 0
            && u64::from(w) * u64::from(h) <= 8192 * 4320
            && rgba.len() == w as usize * h as usize * 4
    );
    let stride = w as usize * 4;
    for y in 0..h as usize / 2 {
        let (top, bottom) = rgba.split_at_mut((h as usize - 1 - y) * stride);
        top[y * stride..(y + 1) * stride].swap_with_slice(&mut bottom[..stride]);
    }
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(
        &rgba,
        w,
        h,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(png)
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
    snapshot_name_at(video_path, &now_hms())
}

fn snapshot_name_at(video_path: Option<&Path>, time: &str) -> String {
    let base = video_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("frame")
        .to_string();
    format!("{base}_{time}.png")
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
pub fn write_png(png: &[u8], file_name: &str, dirs: &[PathBuf]) -> anyhow::Result<PathBuf> {
    use std::io::ErrorKind;

    anyhow::ensure!(valid_file_name(file_name), "недопустимое имя снимка");
    let publish = |dir: &Path| -> anyhow::Result<PathBuf> {
        let mut path = dir.join(file_name);
        let mut stage = StagedFile::bytes(&path, png)?;
        let stem = file_name.strip_suffix(".png").unwrap_or(file_name);
        // При совпадении имён повторяем только публикацию готового PNG.
        for suffix in 1..=u32::MAX {
            match stage.publish_new(&path) {
                Ok(()) => return Ok(path),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    path = dir.join(format!("{stem}-{suffix}.png"));
                }
                Err(err) => return Err(err.into()),
            }
        }
        anyhow::bail!("нет свободного имени для снимка")
    };
    let mut last_error = anyhow::anyhow!("нет доступной папки для снимка");
    for dir in dirs {
        match publish(dir) {
            Err(err)
                if matches!(
                    err.downcast_ref::<std::io::Error>()
                        .map(std::io::Error::kind),
                    Some(
                        ErrorKind::NotFound
                            | ErrorKind::PermissionDenied
                            | ErrorKind::ReadOnlyFilesystem
                    )
                ) =>
            {
                last_error = err
            }
            result => return result,
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimap_dimensions_are_bounded_and_display_oriented() {
        assert_eq!(minimap_dimensions(1920, 1080, 1.0, 0), Some((256, 144)));
        assert_eq!(minimap_dimensions(1920, 1080, 1.0, 1), Some((81, 144)));
        assert_eq!(
            minimap_dimensions(720, 576, 16.0 / 15.0, 1),
            Some((108, 144))
        );
        assert_eq!(minimap_dimensions(0, 1080, 1.0, 0), None);
        assert_eq!(minimap_dimensions(1920, 1080, f32::NAN, 0), None);
    }

    #[test]
    fn reduced_scaler_keeps_both_halves_of_full_frame() {
        use av::{AVColorRange as R, AVColorSpace as S};
        // NV12 is the packaged 8-bit Media Foundation decoder's output and
        // one of the CPU-backed layouts actually accepted by the video pass.
        // Rec.709 limited-range red and blue occupy the whole two halves.
        let mut frame = sized_test_frame(av::AVPixelFormat::AV_PIX_FMT_NV12, 512, 288);
        // SAFETY: FFmpeg allocated one full luma and one half-height
        // interleaved chroma plane for this writable NV12 frame.
        unsafe {
            let f = &mut *frame.as_mut_ptr();
            f.colorspace = S::AVCOL_SPC_BT709;
            f.color_range = R::AVCOL_RANGE_MPEG;
            for y in 0..288usize {
                for x in 0..512usize {
                    f.data[0]
                        .add(y * f.linesize[0] as usize + x)
                        .write(if x < 256 { 63 } else { 32 });
                }
            }
            for y in 0..144usize {
                for x in 0..256usize {
                    let uv = if x < 128 { [102, 240] } else { [240, 118] };
                    f.data[1]
                        .add(y * f.linesize[1] as usize + x * 2)
                        .cast::<[u8; 2]>()
                        .write(uv);
                }
            }
            let (mut pixels, stride) = scale_rgba(&frame, 256, 144).unwrap();
            assert!(pixels.len() <= 256 * 144 * 4 + 31 * 144);
            // Away from the color boundary, the Rec.709 oracle matches
            // pure RGB red/blue to within swscale's integer rounding.
            for y in [12, 72, 131] {
                for (x, expected) in [(32, [255u8, 0, 0]), (224, [0, 0, 255])] {
                    let pixel = &pixels[y * stride + x * 4..y * stride + x * 4 + 4];
                    for (&got, want) in pixel[..3].iter().zip(expected) {
                        assert!(
                            got.abs_diff(want) <= 3,
                            "unexpected Rec.709 pixel {pixel:?}"
                        );
                    }
                    assert_eq!(pixel[3], 255);
                }
            }
            pack_rgba(&mut pixels, stride, 0, 0, 256, 144);
            assert_eq!(pixels.len(), 256 * 144 * 4);
        }
    }

    #[test]
    fn reduced_scaler_still_rejects_non_renderable_layout() {
        // RGBA is valid to libavutil but absent from Koma's renderable
        // source-format whitelist (the output format is separately RGBA).
        // SAFETY: FFmpeg owns the valid allocated frame throughout the call.
        let frame = sized_test_frame(av::AVPixelFormat::AV_PIX_FMT_RGBA, 32, 32);
        assert!(unsafe { scale_rgba(&frame, 16, 16) }.is_err());
    }

    fn test_frame(format: av::AVPixelFormat) -> ffi::AvFrame {
        sized_test_frame(format, 16, 8)
    }

    fn sized_test_frame(format: av::AVPixelFormat, width: i32, height: i32) -> ffi::AvFrame {
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mut frame = ffi::AvFrame::new();
        // SAFETY: пустой кадр, формат и размеры заданы перед выделением памяти.
        unsafe {
            let f = &mut *frame.as_mut_ptr();
            f.width = width;
            f.height = height;
            f.format = format as i32;
            assert_eq!(av::av_frame_get_buffer(f, 32), 0);
        }
        frame
    }

    #[test]
    fn snapshot_uses_frame_matrix_and_range() {
        use av::{AVColorRange as R, AVColorSpace as S};
        let mut frame = test_frame(av::AVPixelFormat::AV_PIX_FMT_YUV444P);
        // Опорный YCbCr (100, 90, 190). RGB вычислен по коэффициентам
        // Kr/Kb для BT.601, BT.709 и BT.2020 NCL, допуск swscale — 2 кода.
        // SAFETY: все три плана YUV444P имеют размер 16×8.
        unsafe {
            let f = &mut *frame.as_mut_ptr();
            for (i, value) in [100, 90, 190].into_iter().enumerate() {
                for y in 0..8 {
                    f.data[i]
                        .add(y * f.linesize[i] as usize)
                        .write_bytes(value, 16);
                }
            }
        }
        for (matrix, range, expected) in [
            (S::AVCOL_SPC_SMPTE170M, R::AVCOL_RANGE_MPEG, [197, 62, 21]),
            (S::AVCOL_SPC_SMPTE170M, R::AVCOL_RANGE_JPEG, [187, 69, 33]),
            (S::AVCOL_SPC_BT709, R::AVCOL_RANGE_MPEG, [209, 73, 18]),
            (S::AVCOL_SPC_BT709, R::AVCOL_RANGE_JPEG, [198, 78, 29]),
            (S::AVCOL_SPC_BT2020_NCL, R::AVCOL_RANGE_MPEG, [202, 65, 16]),
            (S::AVCOL_SPC_BT2020_NCL, R::AVCOL_RANGE_JPEG, [191, 71, 29]),
        ] {
            // SAFETY: кадр заполнен, метаданные меняются только между конверсиями.
            let (rgba, _, _) = unsafe {
                (*frame.as_mut_ptr()).colorspace = matrix;
                (*frame.as_mut_ptr()).color_range = range;
                snapshot_rgba(&frame, None).expect("RGBA")
            };
            for pixel in rgba.as_chunks::<4>().0 {
                for (actual, reference) in pixel[..3].iter().zip(expected) {
                    assert!(
                        actual.abs_diff(reference) <= 2,
                        "{matrix:?} {range:?} {pixel:?}"
                    );
                }
                assert_eq!(pixel[3], 255);
            }
        }
    }

    #[test]
    fn odd_main10_snapshots_apply_matrix_without_display_tone_mapping() {
        use av::{AVColorSpace as S, AVColorTransferCharacteristic as T, AVPixelFormat as P};
        for format in [P::AV_PIX_FMT_YUV420P10LE, P::AV_PIX_FMT_P010LE] {
            let mut frame = sized_test_frame(format, 17, 9);
            // Последняя полоса scripts/color_fixture.py. При нечётных размерах
            // кадра каждая плоскость цветности содержит ceil(17/2) × ceil(9/2).
            // SAFETY: av_frame_get_buffer выделил строки с выравниванием 32.
            unsafe {
                let f = &mut *frame.as_mut_ptr();
                f.color_range = av::AVColorRange::AVCOL_RANGE_MPEG;
                let packed = format == P::AV_PIX_FMT_P010LE;
                for (i, code) in [324u16, 360, 800].into_iter().enumerate() {
                    let (width, height) = if i == 0 { (17, 9) } else { (9, 5) };
                    let plane = if packed { i.min(1) } else { i };
                    let value = if packed { code << 6 } else { code };
                    for y in 0..height {
                        let row = f.data[plane].add(y * f.linesize[plane] as usize);
                        for x in 0..width {
                            let word = if packed && i > 0 { x * 2 + i - 1 } else { x };
                            row.add(2 * word)
                                .cast::<[u8; 2]>()
                                .write(value.to_le_bytes());
                        }
                    }
                }
            }
            // F12 сохраняет нелинейные RGB-коды без ICC и HDR-тонмаппинга.
            for (matrix, trc, expected) in [
                (S::AVCOL_SPC_BT709, T::AVCOL_TRC_IEC61966_2_1, [205, 45, 0]),
                (
                    S::AVCOL_SPC_BT2020_NCL,
                    T::AVCOL_TRC_SMPTE2084,
                    [197, 36, 0],
                ),
                (
                    S::AVCOL_SPC_BT2020_NCL,
                    T::AVCOL_TRC_ARIB_STD_B67,
                    [197, 36, 0],
                ),
            ] {
                // SAFETY: метаданные меняются только между конверсиями.
                let (rgba, w, h) = unsafe {
                    (*frame.as_mut_ptr()).colorspace = matrix;
                    (*frame.as_mut_ptr()).color_trc = trc;
                    snapshot_rgba(&frame, None).expect("RGBA")
                };
                assert_eq!((w, h, rgba.len()), (17, 9, 17 * 9 * 4));
                for pixel in rgba.as_chunks::<4>().0 {
                    assert!(
                        pixel[..3]
                            .iter()
                            .zip(expected)
                            .all(|(a, b)| a.abs_diff(b) <= 3),
                        "{format:?} {trc:?} {pixel:?} expected {expected:?}"
                    );
                    assert_eq!(pixel[3], 255);
                }
            }
        }
    }

    #[test]
    fn snapshot_rejects_short_chroma_pitch() {
        let mut frame = test_frame(av::AVPixelFormat::AV_PIX_FMT_P010LE);
        // SAFETY: буферы кадра остаются выделенными. Шаг UV короче
        // обязательных 8 пар по 4 байта, проверка должна отклонить его до sws.
        unsafe {
            (*frame.as_mut_ptr()).linesize[1] = 16;
            assert!(snapshot_rgba(&frame, None).is_err());
        }
    }

    #[test]
    fn snapshot_rgb_crop_with_negative_stride() {
        let mut frame = test_frame(av::AVPixelFormat::AV_PIX_FMT_RGB24);
        let crop = FrameRect {
            x0: 3.0,
            y0: 1.0,
            x1: 5.0,
            y1: 3.0,
        };
        // SAFETY: каждая строка содержит 16 трёхбайтовых пикселей. Начало
        // последней строки и отрицательный шаг задают обратный порядок строк.
        let (rgba, w, h) = unsafe {
            let f = &mut *frame.as_mut_ptr();
            let stride = f.linesize[0] as usize;
            for y in 0..8 {
                for x in 0..16 {
                    let p = f.data[0].add(y * stride + 3 * x);
                    p.cast::<[u8; 3]>().write([x as u8, y as u8, 77]);
                }
            }
            f.data[0] = f.data[0].add(7 * stride);
            f.linesize[0] = -f.linesize[0];
            snapshot_rgba(&frame, Some(crop)).expect("кроп RGB24")
        };
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            [3, 6, 77, 255, 4, 6, 77, 255, 3, 5, 77, 255, 4, 5, 77, 255]
        );
    }

    #[test]
    fn snapshot_p010_odd_crop_matches_full_frame() {
        let mut frame = test_frame(av::AVPixelFormat::AV_PIX_FMT_P010LE);
        let crop = FrameRect {
            x0: 3.0,
            y0: 1.0,
            x1: 12.0,
            y1: 6.0,
        };
        // SAFETY: 16 слов на строку Y и 8 пар CbCr на строку UV.
        unsafe {
            let f = &mut *frame.as_mut_ptr();
            for (plane, rows) in [(0, 8), (1, 4)] {
                for y in 0..rows {
                    for x in 0..16 {
                        let code = (320 + 16 * x + 24 * y) as u16;
                        let p = f.data[plane].add(y * f.linesize[plane] as usize + 2 * x);
                        p.cast::<[u8; 2]>().write((code << 6).to_le_bytes());
                    }
                }
            }
            let (full, _, _) = snapshot_rgba(&frame, None).expect("кадр P010");
            let (part, w, h) = snapshot_rgba(&frame, Some(crop)).expect("кроп P010");
            assert_eq!((w, h), (9, 5));
            for (y, row) in part.as_chunks::<36>().0.iter().enumerate() {
                let start = ((y + 1) * 16 + 3) * 4;
                assert_eq!(row, &full[start..start + 9 * 4]);
            }
        }
    }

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
        let buf = vec![1u8, 0, 0, 255, 0, 1, 0, 255];
        let out = apply_orientation(buf.clone(), 2, 1, 0, true, false);
        assert_eq!(&out[0..4], &[0, 1, 0, 255], "flip_h меняет порядок по x");
        let out = apply_orientation(buf, 1, 2, 0, false, true);
        assert_eq!(&out[0..4], &[0, 1, 0, 255], "flip_v меняет порядок по y");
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
        let name = snapshot_name_at(Some(Path::new("/media/clip.mkv")), "11-22-33");
        assert!(
            name.starts_with("clip_") && name.ends_with(".png"),
            "{name}"
        );
        let suffix = name.trim_start_matches("clip_").trim_end_matches(".png");
        assert_eq!(suffix.len(), 8, "ЧЧ-ММ-СС: {suffix}");
        assert_eq!(suffix.matches('-').count(), 2);
        assert_eq!(suffix, "11-22-33");
        assert_eq!(snapshot_name_at(None, suffix), "frame_11-22-33.png");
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
        // Несколько F12 за одну секунду запускают независимые рабочие потоки.
        let (path, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| write_png(b"png", &name, &cand).expect("запись снимка"));
            let second = write_png(b"second", &name, &cand).expect("повторный снимок");
            (first.join().unwrap(), second)
        });
        assert_eq!(path.parent(), Some(std::env::temp_dir().as_path()));
        assert_eq!(path.parent(), second.parent());
        assert_ne!(path, second);
        assert_eq!(std::fs::read(&path).unwrap(), b"png");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        std::fs::remove_file(&second).ok();
        std::fs::remove_file(&path).ok();
    }
}

#[cfg(test)]
mod integration {
    use super::*;

    /// Интеграционный тест снимка (как koma_decoder_monotonic — с реальным
    /// FFmpeg): первый кадр `KOMA_REPRO_FILE` конвертируется в RGBA8,
    /// ориентируется, корректируется и кодируется в PNG родного разрешения.
    /// Прогон: `cargo test --locked snapshot_first_frame -- --ignored --nocapture`
    #[test]
    #[ignore = "KOMA_REPRO_FILE: detailed video with even dimensions"]
    fn snapshot_first_frame() {
        let _workers = crate::media::video_dec::fixture_workers();
        use crate::{
            media::video_dec::VideoSession, render::image_edit::ColorAdjustment, video_tools,
        };
        let path =
            std::env::var("KOMA_REPRO_FILE").unwrap_or_else(|_| "/tmp/koma-video/test.mp4".into());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let session = VideoSession::open(
            std::path::Path::new(&path),
            48_000,
            crate::media::video_dec::VideoOpenOptions {
                hwaccel: false,
                ..Default::default()
            },
        )
        .expect("видео-сессия");
        // Первый кадр из очереди (конвейер декодирует без часов).
        let frame = match session
            .frame_rx
            .recv_timeout(std::time::Duration::from_secs(5))
        {
            Ok(crate::media::video_dec::FrameMsg::Frame(f)) => f,
            Ok(crate::media::video_dec::FrameMsg::Eof(_)) => panic!("EOF до первого кадра"),
            Err(err) => panic!("кадр не получен: {err}"),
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

    #[test]
    fn display_png_is_top_down_opaque_and_rejects_bad_readback() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        tx.try_send(Ok((1, 3, vec![1, 2, 3, 0, 4, 5, 6, 42, 7, 8, 9, 99])))
            .unwrap();
        let png = display_png(rx.clone()).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (1, 3));
        assert_eq!(
            decoded.as_raw(),
            &[7, 8, 9, 255, 4, 5, 6, 255, 1, 2, 3, 255]
        );
        tx.try_send(Ok((u32::MAX, u32::MAX, vec![]))).unwrap();
        assert!(display_png(rx.clone()).is_err());
        drop(tx);
        assert!(display_png(rx).is_err());
    }

    /// Размеры IHDR PNG (без зависимостей).
    fn png_dimensions(png: &[u8]) -> (u32, u32) {
        assert!(png.len() > 24);
        let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        (be(&png[16..20]), be(&png[20..24]))
    }
}
