//! Пасс изображений: декодированные `zune-image` кадры загружаются напрямую
//! в libplacebo/OpenGL (без инициализации FFmpeg - AGENT.md, инвариант 2).
//!
//! Декодирование выполняется в рабочем потоке (AGENT.md, инвариант 3),
//! сюда приходит уже готовый interleaved кадр - `set_decoded` из UI-потока,
//! загрузка в `pl_tex` и `pl_render_image` - из `BeforeRendering`.
//!
//! Поддержка больших изображений: если размер превышает лимит текстуры
//! (`GL_MAX_TEXTURE_SIZE` / `pl_gpu_limits.max_tex_2d_dim`), кадр нарезается
//! на сетку тайлов и рендерится по кускам (по одному `pl_render_image` на
//! тайл с обрезкой по видимой области).
//!
//! Редактирование (render/image_edit.rs): ориентация (повороты/отражения)
//! выпекается в буфер рабочим потоком (`bake_pixels` - точная перестановка
//! пикселей, предпросмотр совпадает с экспортом по построению). Эмпирически
//! проверено (KOMA_DUMP): `pl_frame.rotation`/`pl_plane.flipped` во связке
//! с кропнутым перевёрнутым GL-target дают неверную ориентацию - GPU для
//! поворотов не используется. Кроп - GPU: рамка лишь меняет отображаемую
//! область буфера (мгновенно и без потерь). Цветокоррекция -
//! `pl_color_adjustment` в `pl_render_params`.

use core::ffi::{c_int, c_void};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fast_image_resize as fir;
use glow::HasContext;

use super::context::{CLEAR_COLOR, PlaceboContext};
use super::gfx::{GlassGfx, GlassRect, RenderTarget};
use super::gl_state::GlStateGuard;
use super::image_edit::{BG_THUMB_SIDE, ResizeMethod, blurred_thumbnail, resize_pixels};
pub use super::image_edit::{ColorAdjustment, Orientation, Pixels, Rect};
use super::placebo;

/// `GL_RGBA8` - внутренний формат target-обёртки (см. `pl_opengl_wrap_params`).
const GL_RGBA8: c_int = 0x8058;

/// Границы зума относительно aspect-fit: от 1/50 до 256x (верх - чтобы
/// режим 1:1 был достижим для гигантских панорам, где fit ≪ 1).
const MIN_ZOOM: f32 = 0.02;
const MAX_ZOOM: f32 = 256.0;

/// Режим вписывания изображения в окно (для подсветки кнопок тулбара).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FitMode {
    /// Вписать целиком (зум 1 относительно aspect-fit).
    #[default]
    Fit,
    /// Заполнить окно (короткая сторона кадра обрезается).
    Fill,
    /// 1:1 - один пиксель изображения на физический пиксель окна.
    Percent,
}

/// Режим фона вокруг изображения (переключатель «Фон» в тулбаре).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BgMode {
    /// Размытая затемнённая копия самого изображения (cover) - по умолчанию
    /// для фото. Миниатюра готовится при декодировании (0% CPU в рендере).
    #[default]
    Blur,
    /// Плоский тёмный фон (символический `#0F0F14`).
    Dark,
    /// Шахматная сетка - видна под прозрачными участками PNG/WebP/JXL.
    Checker,
    /// Свой цвет (RGB 0..1).
    Custom { r: f32, g: f32, b: f32 },
}

/// Размытая миниатюра для фона: готовится в рабочем потоке при декодировании
/// (даунскейл + multi-pass blur), в рендере - единственная плоская текстура.
pub struct BgThumb {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Pixels>,
}

/// Чистая (без блюра) миниатюра ≤256px для живой гистограммы и пипетки:
/// считается из неё цветокоррекция в реальном времени - 65 тыс. пикселей
/// вместо 24 МП, драг слайдеров остаётся плавным.
pub struct HistThumb {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Pixels>,
}

/// Zero-инициализация POD-структур bindgen; обязательные поля заполняются явно.
unsafe fn zeroed<T>() -> T {
    // SAFETY: POD-структуры C ABI из биндингов libplacebo.
    unsafe { core::mem::zeroed() }
}

/// Аналог инлайн-хелпера `pl_color_space_srgb` (bindgen inline-функции
/// заголовков не генерирует). Для HDR - линейный transfer.
fn frame_color_space(hdr: bool) -> placebo::pl_color_space {
    placebo::pl_color_space {
        primaries: placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
        transfer: if hdr {
            placebo::pl_color_transfer_PL_COLOR_TRC_LINEAR
        } else {
            placebo::pl_color_transfer_PL_COLOR_TRC_SRGB
        },
        hdr: unsafe { zeroed() },
    }
}

/// Bound encoded input and a single packed frame independently. This is
/// not a process-wide memory limit (planes and previews also need storage).
pub(super) const MAX_IMAGE_BYTES: usize = 1 << 30;

fn interleave_rgba<T: Copy + Default + 'static>(
    img: &zune_image::image::Image,
    count: usize,
) -> anyhow::Result<Vec<T>> {
    let planes: Vec<_> = img
        .channels_ref(false)
        .into_iter()
        .map(|c| {
            c.reinterpret_as::<T>()
                .map_err(|e| anyhow::anyhow!("{e:?}"))
        })
        .collect::<anyhow::Result<_>>()?;
    anyhow::ensure!(
        planes.len() == 4 && planes.iter().all(|plane| plane.len() == count),
        "Некорректные размеры каналов RGBA"
    );
    let mut out = Vec::new();
    out.try_reserve_exact(count * 4)?;
    for px in 0..count {
        out.extend_from_slice(&[planes[0][px], planes[1][px], planes[2][px], planes[3][px]]);
    }
    Ok(out)
}

/// Готовое к загрузке в GPU изображение (транспорт UI-поток ↔ воркер).
/// Пиксели - `Arc`: снапшоты редактора и undo-стек клонируют их дёшево.
/// Метаданные изображения для панели «ⓘ» (заполняет декодер-воркер, правки
/// не меняют). Всё, что требует чтения диска/байт - только здесь: UI-поток
/// диска не касается.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TiffPage {
    pub index: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DocumentPage {
    pub index: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Default)]
pub struct ImageMeta {
    /// Identity of a WIC TIFF page; absent for all other stills/animations.
    pub tiff_page: Option<TiffPage>,
    /// Archive identity, including exact member ordinal, name and CRC.
    pub(crate) archive_page: Option<crate::archive::ArchivePage>,
    /// Duration of the first frame if this source supports animated playback.
    pub(crate) animation_delay: Option<Duration>,
    /// Цветовая модель источника: «RGB», «RGBA», «Grayscale», …
    pub channels: String,
    /// Есть ли альфа-канал у источника.
    pub alpha: bool,
    /// Имя встроенного ICC-профиля (None - не встроен).
    pub icc_name: Option<String>,
    /// Дата изменения файла, «ГГГГ-ММ-ДД ЧЧ:ММ» (пусто - неизвестна).
    pub mtime: String,
    /// Формат по сигнатуре файла (magic bytes), например «PNG».
    pub signature: String,
}

pub struct DecodedImage {
    pub(crate) file_version: Option<crate::files::FileVersion>,
    pub(crate) baked: bool,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Pixels>,
    /// Линейный свет (HDR-источник) - влияет на выбор color transfer.
    pub hdr: bool,
    /// Размер файла на диске, байт (0 - декод из памяти, обложка).
    pub file_size: u64,
    /// Имя формата («PNG», «JPEG», «JPEG XL», …).
    pub format: String,
    /// Исходная глубина цвета: 8 / 16 / 32 (float HDR).
    pub bit_depth: u32,
    /// EXIF-теги съёмки (камера/объектив/выдержка/…) - рабочий поток.
    pub exif: Vec<(String, String)>,
    /// Метаданные для панели «ⓘ» (каналы, ICC, дата файла, сигнатура).
    pub meta: ImageMeta,
    /// Размытая миниатюра фона (режим «Размытый»); воркер готовит её вместе
    /// с декодированием, редакторские операции (bake/resize) поле несут как
    /// None - миниатюра живёт отдельно в `ImagePass::bg_thumb`.
    pub bg_thumb: Option<Arc<BgThumb>>,
    /// Чистая миниатюра для гистограммы (как bg_thumb - готовит декодер,
    /// правки поле не переносят: живёт отдельно в `ImagePass::hist_thumb`).
    pub hist_thumb: Option<Arc<HistThumb>>,
    /// Время чтения и декодирования файла (для профилирования).
    pub decode_duration: Option<Duration>,
    /// Время расчёта миниатюры фона (блюр).
    pub bg_thumb_duration: Option<Duration>,
    /// Экранный прокси (≤2560px по длинной стороне): лёгкая текстура для мгновенного показа.
    pub is_proxy: bool,
    /// Фактическая ширина прокси в буфере `pixels` (если is_proxy == true).
    pub proxy_width: u32,
    /// Фактическая высота прокси в буфере `pixels` (если is_proxy == true).
    pub proxy_height: u32,
}

impl Default for DecodedImage {
    fn default() -> Self {
        Self {
            file_version: None,
            baked: false,
            path: String::new(),
            width: 0,
            height: 0,
            pixels: Arc::new(Pixels::U8(Vec::new())),
            hdr: false,
            file_size: 0,
            format: String::new(),
            bit_depth: 0,
            exif: Vec::new(),
            meta: Default::default(),
            bg_thumb: None,
            hist_thumb: None,
            decode_duration: None,
            bg_thumb_duration: None,
            is_proxy: false,
            proxy_width: 0,
            proxy_height: 0,
        }
    }
}

impl Clone for DecodedImage {
    fn clone(&self) -> Self {
        Self {
            file_version: self.file_version,
            baked: self.baked,
            path: self.path.clone(),
            width: self.width,
            height: self.height,
            pixels: Arc::clone(&self.pixels),
            hdr: self.hdr,
            file_size: self.file_size,
            format: self.format.clone(),
            bit_depth: self.bit_depth,
            exif: self.exif.clone(),
            meta: self.meta.clone(),
            bg_thumb: self.bg_thumb.clone(),
            hist_thumb: self.hist_thumb.clone(),
            decode_duration: self.decode_duration,
            bg_thumb_duration: self.bg_thumb_duration,
            is_proxy: self.is_proxy,
            proxy_width: self.proxy_width,
            proxy_height: self.proxy_height,
        }
    }
}

impl DecodedImage {
    /// Быстрый предпросмотр из миниатюры ленты при кэш-промахе.
    pub fn preview_from_thumb(path: &str, width: u32, height: u32, pixels: Arc<Pixels>) -> Self {
        Self {
            file_version: None,
            baked: false,
            path: path.to_string(),
            width,
            height,
            pixels,
            hdr: false,
            file_size: 0,
            format: "PREVIEW".to_string(),
            bit_depth: 8,
            exif: Vec::new(),
            meta: Default::default(),
            bg_thumb: None,
            hist_thumb: None,
            decode_duration: None,
            bg_thumb_duration: None,
            is_proxy: true,
            proxy_width: width,
            proxy_height: height,
        }
    }

    pub fn page_index(&self) -> u32 {
        self.document_page().map_or(0, |page| page.index)
    }

    pub(crate) fn document_page(&self) -> Option<DocumentPage> {
        self.meta
            .archive_page
            .as_ref()
            .map(|p| DocumentPage {
                index: p.index,
                count: p.count,
            })
            .or_else(|| {
                self.meta.tiff_page.map(|p| DocumentPage {
                    index: p.index,
                    count: p.count,
                })
            })
    }

    pub(crate) fn is_archive(&self) -> bool {
        self.meta.archive_page.is_some()
    }

    pub(crate) fn is_readonly_document(&self) -> bool {
        self.is_archive() || self.is_multipage_tiff()
    }

    pub fn is_multipage_tiff(&self) -> bool {
        self.meta.tiff_page.is_some_and(|page| page.count > 1)
    }

    pub fn same_pixels(&self, other: &Self) -> bool {
        let archive_source_matches = if self.is_archive() || other.is_archive() {
            self.path == other.path
                && self.file_version.is_some()
                && self.file_version == other.file_version
        } else {
            true
        };
        archive_source_matches
            && self.meta.tiff_page == other.meta.tiff_page
            && self.meta.archive_page == other.meta.archive_page
            && (Arc::ptr_eq(&self.pixels, &other.pixels)
                || (!self.baked
                    && !other.baked
                    && self.path == other.path
                    && self.file_version.is_some()
                    && self.file_version == other.file_version))
    }

    /// Проверить, есть ли CPU-пиксели в памяти.
    pub fn has_cpu_pixels(&self) -> bool {
        self.pixels.pixel_count() > 0
    }

    /// Гарантировать наличие CPU-пикселей полного родного разрешения
    /// (ленивый декод с диска при входе в пипетку, ресайз, сохранение или выпекание).
    pub fn ensure_full_resolution(&mut self) -> anyhow::Result<Arc<Pixels>> {
        if !self.is_proxy && self.pixels.pixel_count() > 0 {
            return Ok(Arc::clone(&self.pixels));
        }
        if self.path.is_empty() || self.path == "cover-art" {
            anyhow::bail!("нет пути к файлу для повторного декодирования");
        }
        let path = Path::new(&self.path);
        if self.is_readonly_document() {
            let version = self
                .file_version
                .ok_or_else(|| anyhow::anyhow!("Невозможно проверить исходный документ"))?;
            version.verify(path)?;
        }
        let redecoded = decode_image_file_page(path, self.page_index())?;
        anyhow::ensure!(
            !self.baked
                && self.width == redecoded.width
                && self.height == redecoded.height
                && self.meta.tiff_page == redecoded.meta.tiff_page
                && self.meta.archive_page == redecoded.meta.archive_page
                && self.file_version == redecoded.file_version,
            "Исходное изображение изменилось"
        );
        self.pixels = redecoded.pixels;
        self.is_proxy = false;
        self.proxy_width = 0;
        self.proxy_height = 0;
        Ok(Arc::clone(&self.pixels))
    }

    /// Гарантировать наличие CPU-пикселей (если очищены release_cpu_pixels или это прокси).
    pub fn ensure_cpu_pixels(&mut self) -> anyhow::Result<Arc<Pixels>> {
        if !self.is_proxy && self.pixels.pixel_count() > 0 {
            return Ok(Arc::clone(&self.pixels));
        }
        self.ensure_full_resolution()
    }
}

/// Снапшот состояния редактора (undo-стек в image_editor.rs). Пиксели -
/// `Arc`: хранение истории не копирует буферы.
#[derive(Clone)]
pub struct EditSnapshot {
    pub img: DecodedImage,
    pub crop: Option<Rect>,
    pub color: ColorAdjustment,
    pub fit_mode: FitMode,
    /// Произвольный поворот (выравнивание горизонта), градусы.
    pub straighten: f32,
    /// Автообрезка углов.
    pub straighten_auto: bool,
    /// Ориентация, уже выпеченная в `img` относительно исходного файла
    /// (заполняется редактором - пасс не хранит ориентацию).
    pub buffer_orient: Orientation,
}

/// Декод файла в packed RGBA с сохранением родной разрядности:
/// 8 бит -> RGBA8, 16 бит -> RGBA16, float (HDR) -> RGBA32F.
/// Вызывается ТОЛЬКО из рабочего потока (инвариант №3: UI/рендер-поток
/// не читает диск и не декодирует).
pub fn decode_image_file(path: &Path) -> anyhow::Result<DecodedImage> {
    decode_image_file_page(path, 0)
}

pub fn decode_image_file_page(path: &Path, index: u32) -> anyhow::Result<DecodedImage> {
    if crate::archive::is_archive_path(path) {
        return decode_archive_page(path, index);
    }
    #[cfg(not(windows))]
    anyhow::ensure!(index == 0, "Страницы TIFF доступны только в Windows");
    #[cfg(windows)]
    anyhow::ensure!(
        index < crate::media::exif::MAX_TIFF_PAGES,
        "TIFF: индекс страницы превышает допустимый предел"
    );
    let label = crate::router::media_path_text(path)?;
    let t_dec = Instant::now();
    // Файл читается целиком в рабочем потоке: размер и EXIF снимаются из
    // уже прочитанных байт (без повторных обращений к диску), декод - из
    // памяти. Исходная глубина фиксируется ДО конверсии (панель «ⓘ»).
    let version = crate::files::FileVersion::read(path).ok();
    anyhow::ensure!(
        index == 0 || version.is_some(),
        "TIFF: невозможно проверить исходный файл"
    );
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    anyhow::ensure!(
        len <= MAX_IMAGE_BYTES as u64,
        "Файл изображения превышает 1 ГиБ"
    );
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len as usize)?;
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= MAX_IMAGE_BYTES,
        "Файл изображения превышает 1 ГиБ"
    );
    if let Some(v) = version {
        v.verify(path)?;
    }
    let file_size = bytes.len() as u64;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_string();
    // The existing EXIF parser describes IFD0 only. Later pages must not
    // claim the first page's camera, location or other metadata.
    let exif = if index == 0 {
        crate::media::exif::parse(&bytes, &ext)
    } else {
        Vec::new()
    };
    // Метаданные панели «ⓘ»: сигнатура (magic bytes) и дата изменения - из
    // уже прочитанных байт/метаданных (UI-поток диск не трогает).
    let signature = sniff_signature(&bytes).to_string();
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(format_mtime)
        .unwrap_or_default();
    let mut decoded = decode_raster_page(&bytes, label, index)?;
    drop(bytes);
    decoded.file_version = version;
    decoded.file_size = file_size;
    if decoded.format.is_empty() {
        decoded.format = format_name(&ext);
    }
    decoded.exif = exif;
    // The animation signature must never satisfy the single-image
    // direct-save check for a PNG or WebP source.
    decoded.meta.signature = if decoded.meta.animation_delay.is_some() {
        decoded.format.clone()
    } else {
        signature
    };
    decoded.meta.mtime = mtime;
    let dec_dur = t_dec.elapsed();

    let t_bg = Instant::now();
    // Миниатюра фона (режим «Размытый»): даунскейл + блюр в этом же воркере
    // - рендер получает готовую текстуру, 0% CPU в кадре.
    decoded.bg_thumb = make_bg_thumb(decoded.pixels.as_ref(), decoded.width, decoded.height);
    // Чистая миниатюра гистограммы - из того же декодированного буфера.
    decoded.hist_thumb = make_hist_thumb(decoded.pixels.as_ref(), decoded.width, decoded.height);
    let bg_dur = t_bg.elapsed();

    decoded.decode_duration = Some(dec_dur);
    decoded.bg_thumb_duration = Some(bg_dur);
    if decoded.meta.tiff_page.is_some()
        && let Some(v) = version
    {
        v.verify(path)?;
    }
    Ok(decoded)
}

fn decode_archive_page(path: &Path, index: u32) -> anyhow::Result<DecodedImage> {
    let label = crate::router::media_path_text(path)?;
    let version = crate::files::FileVersion::read(path)?;
    let start = Instant::now();
    let (page, bytes) = crate::archive::read_page(path, index, version)?;
    let mut image = decode_zune_raster(&bytes, label, Some(&page.name))?;
    image.exif = crate::media::exif::parse(&bytes, &page.name);
    image.format = if page.name.to_ascii_lowercase().ends_with(".png") {
        "PNG"
    } else {
        "JPEG"
    }
    .into();
    image.file_version = Some(version);
    image.file_size = std::fs::metadata(path)?.len();
    image.meta.mtime = std::fs::metadata(path)?
        .modified()
        .map(format_mtime)
        .unwrap_or_default();
    // The path is the physical archive, not a directly writable PNG/JPEG.
    image.meta.signature = "ZIP/CBZ".into();
    image.meta.archive_page = Some(page);
    drop(bytes);
    image.decode_duration = Some(start.elapsed());
    let bg = Instant::now();
    image.bg_thumb = make_bg_thumb(image.pixels.as_ref(), image.width, image.height);
    image.hist_thumb = make_hist_thumb(image.pixels.as_ref(), image.width, image.height);
    image.bg_thumb_duration = Some(bg.elapsed());
    version.verify(path)?;
    Ok(image)
}

/// Декод изображения из памяти (обложка аудиофайла из метаданных).
/// Вызывается ТОЛЬКО из рабочего потока.
pub fn decode_image_bytes(bytes: &[u8]) -> anyhow::Result<DecodedImage> {
    let mut decoded = decode_raster(bytes, "cover-art")?;
    decoded.bg_thumb = make_bg_thumb(decoded.pixels.as_ref(), decoded.width, decoded.height);
    Ok(decoded)
}

/// Максимальная сторона экранного прокси (2560px).
pub const PROXY_MAX_SIDE: u32 = 2560;

/// Создать экранный прокси (≤2560px по длинной стороне) из декодированного кадра.
/// Для изображений ≤2560px возвращает исходный кадр без лишних аллокаций.
pub fn make_proxy_image(mut decoded: DecodedImage) -> DecodedImage {
    let (w, h) = (decoded.width, decoded.height);
    if decoded.meta.animation_delay.is_some()
        || w.max(h) <= PROXY_MAX_SIDE
        || matches!(decoded.pixels.as_ref(), Pixels::F32(_))
    {
        return decoded;
    }
    let scale = PROXY_MAX_SIDE as f32 / w.max(h) as f32;
    let (pw, ph) = (
        ((w as f32 * scale).round().max(1.0)) as u32,
        ((h as f32 * scale).round().max(1.0)) as u32,
    );
    let rgba = match decoded.pixels.as_ref() {
        Pixels::U8(v) => std::borrow::Cow::Borrowed(v),
        other => std::borrow::Cow::Owned(other.to_rgba8()),
    };
    if let Ok(src) = fir::images::ImageRef::new(w, h, &rgba, fir::PixelType::U8x4) {
        let mut dst = fir::images::Image::new(pw, ph, fir::PixelType::U8x4);
        let options = fir::ResizeOptions::default()
            .resize_alg(fir::ResizeAlg::Interpolation(fir::FilterType::Bilinear));
        if fir::Resizer::new().resize(&src, &mut dst, &options).is_ok() {
            decoded.is_proxy = true;
            decoded.proxy_width = pw;
            decoded.proxy_height = ph;
            decoded.pixels = Arc::new(Pixels::U8(dst.into_vec()));
        }
    }
    decoded
}

/// Декод файла с немедленным созданием экранного прокси (рабочий поток предзагрузки):
/// пиксели оригинала не удерживаются в RAM - кэш предзагрузки хранит лёгкие ~10-14 МБ копии.
pub fn decode_image_proxy(path: &Path) -> anyhow::Result<DecodedImage> {
    let decoded = decode_image_file(path)?;
    Ok(make_proxy_image(decoded))
}

/// Имя формата по расширению (для панели характеристик).
fn format_name(ext: &str) -> String {
    match ext.to_ascii_lowercase().as_str() {
        "png" => "PNG",
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG",
        "jxl" => "JPEG XL",
        "webp" => "WebP",
        "bmp" => "BMP",
        "hdr" => "Radiance HDR",
        "exr" => "OpenEXR",
        "ppm" | "pgm" | "pam" | "pfm" => "Netpbm",
        "qoi" => "QOI",
        "ff" | "farbfeld" => "Farbfeld",
        "" => "неизвестен",
        other => other,
    }
    .to_string()
}

/// Глубина цвета исходного изображения (до конверсии), бит.
fn source_depth_bits(depth: zune_core::bit_depth::BitDepth) -> u32 {
    match depth {
        zune_core::bit_depth::BitDepth::Eight => 8,
        zune_core::bit_depth::BitDepth::Sixteen => 16,
        _ => 32,
    }
}

fn check_frame_size(
    width: usize,
    height: usize,
    depth: zune_core::bit_depth::BitDepth,
) -> anyhow::Result<()> {
    let bytes_per_pixel = source_depth_bits(depth) as usize / 8 * 4;
    anyhow::ensure!(
        width > 0
            && height > 0
            && width
                .checked_mul(height)
                .is_some_and(|pixels| pixels <= MAX_IMAGE_BYTES / bytes_per_pixel),
        "Недопустимый размер изображения {width}×{height} (лимит RGBA — 1 ГиБ)"
    );
    Ok(())
}

/// Validate the packed RGBA contract before a codec hands its buffer to the renderer.
pub(crate) fn from_pixels(
    label: &str,
    width: u32,
    height: u32,
    pixels: Pixels,
    format: &str,
    alpha: bool,
) -> anyhow::Result<DecodedImage> {
    use zune_core::bit_depth::BitDepth;
    let (samples, depth) = match &pixels {
        Pixels::U8(v) => (v.len(), BitDepth::Eight),
        Pixels::U16(v) => (v.len(), BitDepth::Sixteen),
        Pixels::F32(v) => (v.len(), BitDepth::Float32),
    };
    check_frame_size(width as usize, height as usize, depth)?;
    anyhow::ensure!(
        samples == width as usize * height as usize * 4,
        "Неверная длина растра {format}"
    );
    Ok(DecodedImage {
        path: label.into(),
        width,
        height,
        pixels: Arc::new(pixels),
        hdr: depth == BitDepth::Float32,
        format: format.into(),
        bit_depth: source_depth_bits(depth),
        meta: ImageMeta {
            channels: if alpha { "RGBA" } else { "RGB" }.into(),
            alpha,
            ..Default::default()
        },
        ..Default::default()
    })
}

fn decode_raster(bytes: &[u8], label: &str) -> anyhow::Result<DecodedImage> {
    decode_raster_page(bytes, label, 0)
}

fn decode_raster_page(bytes: &[u8], label: &str, index: u32) -> anyhow::Result<DecodedImage> {
    anyhow::ensure!(
        bytes.len() <= MAX_IMAGE_BYTES,
        "Файл изображения превышает 1 ГиБ"
    );
    if index != 0 {
        #[cfg(windows)]
        return super::wic::decode_page(bytes, label, index)?
            .ok_or_else(|| anyhow::anyhow!("Выбор страницы поддерживается только для TIFF"));
        #[cfg(not(windows))]
        anyhow::bail!("Страницы TIFF доступны только в Windows");
    }
    if let Some(decoded) = crate::animation::first_frame(bytes, label)? {
        return Ok(decoded);
    }
    if let Some(decoded) = super::stills::decode(bytes, label)? {
        return Ok(decoded);
    }
    #[cfg(windows)]
    if let Some(decoded) = super::wic::decode(bytes, label)? {
        return Ok(decoded);
    }
    decode_zune_raster(bytes, label, None)
}

fn archive_static_png(bytes: &[u8]) -> bool {
    // The zune decoder is still-only, but reject APNG explicitly rather
    // than quietly treating an animation as a document page.
    let Some(mut chunks) = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n") else {
        return false;
    };
    for _ in 0..65_536 {
        let Some(header) = chunks.get(..8) else {
            return false;
        };
        let length = u32::from_be_bytes(header[..4].try_into().expect("chunk header")) as usize;
        if &header[4..8] == b"acTL" {
            return false;
        }
        let Some(next) = length.checked_add(12).and_then(|n| chunks.get(n..)) else {
            return false;
        };
        if &header[4..8] == b"IEND" {
            return length == 0 && next.is_empty();
        }
        chunks = next;
    }
    false
}

fn decode_zune_raster(
    bytes: &[u8],
    label: &str,
    archive_name: Option<&str>,
) -> anyhow::Result<DecodedImage> {
    use zune_core::bytestream::ZCursor;
    use zune_image::codecs::ImageFormat;

    let max_side = if archive_name.is_some() {
        16_384
    } else {
        1 << 24
    };
    let options = zune_core::options::DecoderOptions::default()
        .set_max_width(max_side)
        .set_max_height(max_side)
        .png_set_decode_animated(false)
        .jxl_set_decode_animated(false);
    let (format, source) = ImageFormat::guess_format(ZCursor::new(bytes))
        .ok_or_else(|| anyhow::anyhow!("{label}: неизвестный формат изображения"))?;
    if let Some(name) = archive_name {
        let expect_png = name.to_ascii_lowercase().ends_with(".png");
        anyhow::ensure!(
            if expect_png {
                format == ImageFormat::PNG && archive_static_png(bytes)
            } else {
                format == ImageFormat::JPEG
            },
            "ZIP: only matching static JPEG/PNG pages are supported"
        );
    }
    let mut decoder = format.decoder_with_options(source, options)?;
    let header = decoder
        .read_headers()?
        .ok_or_else(|| anyhow::anyhow!("{label}: нет заголовка изображения"))?;
    let (width, height) = header.dimensions();
    check_frame_size(width, height, header.depth())?;
    if archive_name.is_some() {
        anyhow::ensure!(
            width <= 16_384
                && height <= 16_384
                && width
                    .checked_mul(height)
                    .and_then(|n| n.checked_mul(source_depth_bits(header.depth()) as usize / 8 * 4))
                    .is_some_and(|bytes| bytes <= 128 << 20),
            "ZIP: page exceeds the 128 MiB raster limit"
        );
    }
    // Both decoders allocate the declared raster before detecting EOF.
    // Reject impossible payloads first. This is only a lower bound, so the
    // decoder still validates the header, opcodes and actual sample count.
    let pixels = width * height; // bounded by check_frame_size
    let minimum = match format {
        // QOI has a 14-byte header, 8-byte trailer and runs of at most 62.
        ImageFormat::QOI => 22 + pixels.div_ceil(62),
        // zune-ppm supports binary PGM, PPM, PAM and PFM.
        ImageFormat::PPM => {
            pixels * decoder.out_colorspace().num_components() * header.depth().size_of()
        }
        _ => 0,
    };
    anyhow::ensure!(
        bytes.len() >= minimum,
        "{label}: неполные данные изображения"
    );
    // zune-farbfeld 0.5.2 compares the u16 sample count to a byte count.
    // The payload is already packed RGBA, in big-endian order.
    let img = if format == ImageFormat::Farbfeld {
        let payload = bytes
            .get(16..)
            .filter(|data| data.len() == width * height * 8)
            .ok_or_else(|| anyhow::anyhow!("{label}: неверная длина Farbfeld"))?;
        let rgba: Vec<_> = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_be_bytes(*b))
            .collect();
        zune_image::image::Image::from_u16(
            &rgba,
            width,
            height,
            zune_core::colorspace::ColorSpace::RGBA,
        )
    } else {
        decoder.decode()?
    };
    drop(decoder);
    anyhow::ensure!(
        img.dimensions() == (width, height),
        "{label}: размеры изображения не совпадают с заголовком"
    );
    let depth = img.depth();
    let mut decoded = image_to_decoded(img, label)?;
    decoded.bit_depth = source_depth_bits(depth);
    if let Some(value) = crate::media::exif::orientation(bytes) {
        apply_exif_orientation(&mut decoded, value);
    }
    Ok(decoded)
}

pub(crate) fn apply_exif_orientation(decoded: &mut DecodedImage, value: u16) {
    // Orientation applies vertical reflection before clockwise quarter turns.
    let (quarter_turns, flip_v) = match value {
        2 => (2, true),
        3 => (2, false),
        4 => (0, true),
        5 => (1, true),
        6 => (1, false),
        7 => (3, true),
        8 => (3, false),
        _ => return,
    };
    let orient = Orientation {
        quarter_turns,
        flip_v,
    };
    let (w, h) = (decoded.width, decoded.height);
    decoded.pixels = Arc::new(orient.bake_pixels(&decoded.pixels, w, h));
    (decoded.width, decoded.height) = orient.dims(w, h);
}

/// Конверсия декодированного `zune-image` кадра в packed RGBA для GPU.
fn image_to_decoded(
    mut img: zune_image::image::Image,
    label: &str,
) -> anyhow::Result<DecodedImage> {
    let src_colorspace = img.colorspace();
    let src_depth = img.depth();
    let hdr = src_depth == zune_core::bit_depth::BitDepth::Float32;

    let (width, height) = img.metadata().dimensions();
    check_frame_size(width, height, src_depth)?;
    img.convert_color(zune_core::colorspace::ColorSpace::RGBA)?;
    let count = width * height;
    let pixels = match img.depth() {
        zune_core::bit_depth::BitDepth::Float32 => Pixels::F32(interleave_rgba(&img, count)?),
        zune_core::bit_depth::BitDepth::Sixteen => Pixels::U16(interleave_rgba(&img, count)?),
        zune_core::bit_depth::BitDepth::Eight => Pixels::U8(interleave_rgba(&img, count)?),
        _ => anyhow::bail!("{label}: неподдерживаемая глубина цвета"),
    };
    let (width, height) = (width as u32, height as u32);

    tracing::info!(
        target: "render",
        path = label,
        width,
        height,
        src_colorspace = ?src_colorspace,
        src_depth = ?src_depth,
        hdr,
        "изображение декодировано (zune-image)"
    );

    // Метаданные панели «ⓘ»: цветовая модель по исходному пространству,
    // имя встроенного ICC-профиля (чанк уже в памяти - разбирается без диска).
    let (channels, alpha) = colorspace_channels(src_colorspace);
    let icc_name = img
        .metadata()
        .icc_chunk()
        .and_then(|icc| crate::media::exif::icc_profile_name(icc));

    Ok(DecodedImage {
        file_version: None,
        baked: false,
        path: label.to_string(),
        width,
        height,
        pixels: Arc::new(pixels),
        hdr,
        file_size: 0,
        format: String::new(),
        bit_depth: 0,
        exif: Vec::new(),
        meta: ImageMeta {
            channels: channels.to_string(),
            alpha,
            icc_name,
            mtime: String::new(),
            signature: String::new(),
            animation_delay: None,
            tiff_page: None,
            archive_page: None,
        },
        bg_thumb: None,
        hist_thumb: None,
        decode_duration: None,
        bg_thumb_duration: None,
        is_proxy: false,
        proxy_width: 0,
        proxy_height: 0,
    })
}

/// Цветовая модель источника: человекочитаемое имя + признак альфы.
fn colorspace_channels(cs: zune_core::colorspace::ColorSpace) -> (&'static str, bool) {
    use zune_core::colorspace::ColorSpace as Cs;
    match cs {
        Cs::RGB | Cs::BGR => ("RGB", false),
        Cs::RGBA | Cs::BGRA | Cs::ARGB => ("RGBA", true),
        Cs::Luma => ("Grayscale", false),
        Cs::LumaA => ("Grayscale + альфа", true),
        Cs::YCbCr => ("YCbCr", false),
        Cs::HSL => ("HSL", false),
        Cs::HSV => ("HSV", false),
        Cs::CMYK => ("CMYK", false),
        Cs::YCCK => ("YCCK", false),
        _ => ("неизвестна", false),
    }
}

/// Дата изменения: «ГГГГ-ММ-ДД ЧЧ:ММ» (без chrono - алгоритм гражданского
/// календаря по дням от эпохи).
fn format_mtime(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // civil_from_days (Howard Hinnant) - дни от 1970-01-01 → (y, m, d).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// Формат по сигнатуре файла (magic bytes) - для сверки с расширением.
fn sniff_signature(bytes: &[u8]) -> &'static str {
    #[cfg(windows)]
    if let Some(name) = super::wic::detect(bytes) {
        return name;
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "GIF"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "PNG"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "JPEG"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "WebP"
    } else if bytes.starts_with(b"\x00\x00\x00\x0CJXL") || bytes.starts_with(&[0xFF, 0x0A]) {
        "JPEG XL"
    } else if bytes.starts_with(b"\0\0\x01\0") {
        "ICO"
    } else if bytes.starts_with(b"BM") {
        "BMP"
    } else if bytes.starts_with(b"qoif") {
        "QOI"
    } else if bytes.starts_with(b"#?RADIANCE") || bytes.starts_with(b"#?RGBE") {
        "Radiance HDR"
    } else if bytes.starts_with(b"farbfeld") {
        "Farbfeld"
    } else if bytes.first() == Some(&b'P')
        && bytes
            .get(1)
            .is_some_and(|c| matches!(c, b'1'..=b'7' | b'f' | b'F'))
    {
        "Netpbm"
    } else {
        "неизвестна"
    }
}

/// Размытая миниатюра фона из декодированных пикселей (рабочий поток).
/// HDR/16-бит приводятся к 8 битам - фон не требует точности.
pub(crate) fn make_bg_thumb(pixels: &Pixels, width: u32, height: u32) -> Option<Arc<BgThumb>> {
    let rgba = match pixels {
        Pixels::U8(v) => std::borrow::Cow::Borrowed(v),
        other => std::borrow::Cow::Owned(other.to_rgba8()),
    };
    match blurred_thumbnail(&rgba, width, height, BG_THUMB_SIDE) {
        Ok((px, w, h)) => Some(Arc::new(BgThumb {
            width: w,
            height: h,
            pixels: Arc::new(Pixels::U8(px)),
        })),
        Err(err) => {
            tracing::warn!(target: "render", error = %err, "миниатюра фона не построена - будет тёмный фон");
            None
        }
    }
}

/// Чистая миниатюра гистограммы ≤256px (рабочий поток, без блюра -
/// гистограмма и пипетка должны видеть реальные тона).
pub(crate) fn make_hist_thumb(pixels: &Pixels, width: u32, height: u32) -> Option<Arc<HistThumb>> {
    let rgba = match pixels {
        Pixels::U8(v) => std::borrow::Cow::Borrowed(v),
        other => std::borrow::Cow::Owned(other.to_rgba8()),
    };
    // Даунскейл с сохранением пропорций (апскейл запрещён).
    let scale = f32::min(
        BG_THUMB_SIDE as f32 / width as f32,
        BG_THUMB_SIDE as f32 / height as f32,
    )
    .min(1.0);
    let (tw, th) = (
        ((width as f32 * scale).round().max(1.0)) as u32,
        ((height as f32 * scale).round().max(1.0)) as u32,
    );
    match resize_pixels(
        &Pixels::U8(rgba.to_vec()),
        width,
        height,
        tw,
        th,
        ResizeMethod::Bilinear,
    ) {
        Ok(Pixels::U8(px)) => Some(Arc::new(HistThumb {
            width: tw,
            height: th,
            pixels: Arc::new(Pixels::U8(px)),
        })),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(target: "render", error = %err, "миниатюра гистограммы не построена");
            None
        }
    }
}

/// Снимок характеристик активного изображения (для панели «ⓘ», UI-поток).
pub struct ImageInfoSnapshot {
    pub width: u32,
    pub height: u32,
    pub hdr: bool,
    /// Глубина цвета, бит (8 / 16 / 32 float).
    pub bit_depth: u32,
    /// Размер файла на диске, байт (0 - обложка из памяти).
    pub file_size: u64,
    /// Имя формата.
    pub format: String,
    /// Число тайлов на GPU (1 - изображение целиком в одной текстуре).
    pub tiles: u32,
    /// EXIF-теги съёмки.
    pub exif: Vec<(String, String)>,
    /// Цветовая модель и каналы источника («RGB», «RGBA», «Grayscale», …).
    pub channels: String,
    /// Альфа-канал есть.
    pub alpha: bool,
    /// Имя встроенного ICC-профиля (None - не встроен).
    pub icc_name: Option<String>,
    /// Дата изменения файла («ГГГГ-ММ-ДД ЧЧ:ММ»).
    pub mtime: String,
    /// Формат по сигнатуре файла (magic bytes).
    pub signature: String,
}

/// Нарезка изображения размера `width x height` на сетку тайлов со стороной
/// не более `max` (последний тайл строки/столбца - остаток). Чистая функция,
/// покрыта юнит-тестами.
pub fn tile_rects(width: u32, height: u32, max: u32) -> anyhow::Result<Vec<Rect>> {
    anyhow::ensure!(max > 0 && width > 0 && height > 0, "некорректные размеры");
    let mut rects = Vec::new();
    let mut y = 0;
    while y < height {
        let mut x = 0;
        while x < width {
            rects.push(Rect {
                x,
                y,
                w: max.min(width - x),
                h: max.min(height - y),
            });
            x += max;
        }
        y += max;
    }
    Ok(rects)
}

/// Тайл: загруженная текстура и его прямоугольник в координатах изображения.
struct Tile {
    tex: placebo::pl_tex,
    rect: Rect,
}

/// Вид: зум относительно aspect-fit (отображаемой области) и смещение центра
/// изображения от центра окна (физические пиксели). Пересчитывается в
/// прямоугольник на каждом кадре.
#[derive(Debug, Clone, Copy)]
struct View {
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
        }
    }
}

/// Aspect-fit: масштаб (физ. пиксели окна / пиксель изображения).
fn fit_scale(img_w: u32, img_h: u32, win_w: f32, win_h: f32) -> f32 {
    if img_w == 0 || img_h == 0 {
        return 1.0;
    }
    f32::min(win_w / img_w as f32, win_h / img_h as f32)
}

impl View {
    /// Прямоугольник изображения в окне: (dx, dy) - верхний левый угол,
    /// `scale` - текущий масштаб.
    fn dest_rect(&self, img_w: u32, img_h: u32, win_w: f32, win_h: f32) -> (f32, f32, f32) {
        let fit = fit_scale(img_w, img_h, win_w, win_h);
        let scale = fit * self.zoom;
        let dw = img_w as f32 * scale;
        let dh = img_h as f32 * scale;
        let dx = (win_w - dw) / 2.0 + self.pan_x;
        let dy = (win_h - dh) / 2.0 + self.pan_y;
        (dx, dy, scale)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ImageUploadKey {
    path: String,
    page: Option<TiffPage>,
    archive_page: Option<crate::archive::ArchivePage>,
    file_version: Option<crate::files::FileVersion>,
    width: u32,
    height: u32,
    bit_depth: u32,
    is_proxy: bool,
}

impl From<&DecodedImage> for ImageUploadKey {
    fn from(image: &DecodedImage) -> Self {
        Self {
            path: image.path.clone(),
            page: image.meta.tiff_page,
            archive_page: image.meta.archive_page.clone(),
            file_version: image.file_version,
            width: image.width,
            height: image.height,
            bit_depth: image.bit_depth,
            is_proxy: image.is_proxy,
        }
    }
}

pub struct ImagePass {
    /// Декодировано рабочим потоком, ждёт следующего `BeforeRendering`.
    pending: Option<DecodedImage>,
    /// Изображение, которое рендерится прямо сейчас.
    active: Option<DecodedImage>,
    /// Тайлы активного изображения (один элемент, если лимит не превышен).
    tiles: Vec<Tile>,
    /// Ключ кэша загруженных тайлов: путь + размеры + байт на пиксель + флаг прокси.
    uploaded_key: Option<ImageUploadKey>,
    /// pl_gpu, сохранённый при первой загрузке - для уничтожения в Drop.
    gpu: Option<placebo::pl_gpu>,
    /// `GL_MAX_TEXTURE_SIZE`, запрошенный в RenderingSetup (0 = неизвестен).
    max_tex_size: u32,
    /// Текущий вид (зум/панорамирование).
    view: View,
    /// Физический размер окна с прошлого кадра - для зума к курсору до рендера.
    last_viewport: Option<(f32, f32)>,
    // ---- Состояние редактора (управляется из UI-потока, image_editor.rs) ----
    /// Кроп в пространстве буфера (None - всё изображение).
    crop: Option<Rect>,
    /// Цветокоррекция (считается нашим GPU-пассом трансформации в gfx.rs -
    /// формулы идентичны CPU-экспорту; pl_color_adjustment больше не нужен).
    color: ColorAdjustment,
    /// Произвольный поворот (выравнивание горизонта), градусы −45..45.
    straighten: f32,
    /// Автообрезка углов (зум покрытия повернутым кадром).
    straighten_auto: bool,
    /// Режим вписывания (для подсветки тулбара).
    fit_mode: FitMode,
    /// Отложенный режим вписывания: окно ещё не отрисовалось.
    pending_fit: Option<FitMode>,
    // ---- Фон и стеклянные панели ----
    /// Режим фона вокруг изображения.
    bg_mode: BgMode,
    /// Размытая миниатюра текущего файла (воркер); живёт отдельно от буфера -
    /// правки (поворот/кроп/ресайз) не пересчитывают фон.
    bg_thumb: Option<Arc<BgThumb>>,
    /// Чистая миниатюра гистограммы текущего файла (воркер).
    hist_thumb: Option<Arc<HistThumb>>,
    /// Текстура миниатюры (загружена лениво при первом кадре).
    bg_thumb_tex: Option<placebo::pl_tex>,
    /// GL-инфраструктура (сцена/блюр/шахматка) для фона и стеклянных панелей.
    gfx: GlassGfx,
    /// Прямоугольники стеклянных панелей от UI (физ. пиксели, y вниз).
    /// Приходят через set_glass_rects, применяются в render.
    pending_glass: Vec<GlassRect>,
    /// Длительность последней загрузки текстур на GPU (для профилирования).
    last_upload_duration: Option<Duration>,
    /// Режим обложки аудио: рендерится только размытый фон и композит под стеклянными панелями,
    /// сам кадр по центру не рисуется (рисуется через Slint UI).
    pub is_cover_mode: bool,
}

impl ImagePass {
    pub fn new() -> Self {
        Self {
            pending: None,
            active: None,
            tiles: Vec::new(),
            uploaded_key: None,
            gpu: None,
            max_tex_size: 0,
            view: View::default(),
            last_viewport: None,
            crop: None,
            color: ColorAdjustment::default(),
            straighten: 0.0,
            straighten_auto: true,
            fit_mode: FitMode::Fit,
            pending_fit: None,
            bg_mode: BgMode::default(),
            bg_thumb: None,
            hist_thumb: None,
            bg_thumb_tex: None,
            gfx: GlassGfx::new(),
            pending_glass: Vec::new(),
            last_upload_duration: None,
            is_cover_mode: false,
        }
    }

    /// Лимит текстуры из `GL_MAX_TEXTURE_SIZE` (запрашивается в setup).
    pub fn set_max_tex_size(&mut self, size: u32) {
        self.max_tex_size = size;
    }

    /// Новый декодированный кадр (вызывается из UI-потока). Вид и состояние
    /// редактора сбрасываются на нейтральные.
    pub fn set_decoded(&mut self, mut img: DecodedImage) {
        tracing::info!(
            target: "render",
            path = %img.path,
            width = img.width,
            height = img.height,
            bytes = img.pixels.bytes_per_pixel() * img.pixels.pixel_count(),
            "ImagePass: получено декодированное изображение"
        );
        self.is_cover_mode = img.path == "cover-art";
        // Миниатюра фона нового файла: старая уничтожается вместе с текстурой.
        self.set_bg_thumb(img.bg_thumb.take());
        self.hist_thumb = img.hist_thumb.take();
        // Release the previous textures in render() with a current context.
        self.pending = Some(img);
        self.reset_edit_state();
    }

    /// Change the canvas without resetting the viewport. Invalidate the
    /// texture key only. ensure_uploaded releases old textures while current.
    pub(crate) fn animation_frame(&mut self, frame: &DecodedImage) {
        let Some(img) = self.active_or_pending_mut() else {
            return;
        };
        if img.meta.animation_delay.is_none()
            || img.baked
            || (img.width, img.height) != (frame.width, frame.height)
        {
            return;
        }
        img.pixels = frame.pixels.clone();
        self.hist_thumb = frame.hist_thumb.clone();
        self.bg_thumb = frame.bg_thumb.clone();
        self.uploaded_key = None;
    }

    // ---- Фон и стеклянные панели (UI-поток) ----

    /// Заменить миниатюру фона (сброс текстуры - перезагрузится в кадре).
    fn set_bg_thumb(&mut self, thumb: Option<Arc<BgThumb>>) {
        self.bg_thumb = thumb;
    }

    /// Режим фона вокруг изображения.
    pub fn bg_mode(&self) -> BgMode {
        self.bg_mode
    }

    pub fn set_bg_mode(&mut self, mode: BgMode) {
        self.bg_mode = mode;
    }

    // Cover artwork and the empty window share this pass. They neither
    // inherit nor replace the user's image viewing preference.
    fn display_background(&self) -> BgMode {
        if self.is_cover_mode || !self.has_image() {
            BgMode::Blur
        } else {
            self.bg_mode
        }
    }

    /// Прямоугольники стеклянных панелей (физ. пиксели, y вниз от верха).
    pub fn set_glass_rects(&mut self, rects: Vec<GlassRect>) {
        self.pending_glass = rects;
    }

    /// Новый буфер после операции редактора (ресайз/выпекание ориентации):
    /// вид сбрасывается, но состояние редактора НЕ трогается - его обновляет
    /// вызывающая сторона (`image_editor.rs`) вокруг вызова.
    pub fn set_edited(&mut self, img: DecodedImage) {
        tracing::info!(
            target: "render",
            path = %img.path,
            width = img.width,
            height = img.height,
            "ImagePass: обновлён буфер после правки"
        );
        self.pending = Some(img);
        self.view = View::default();
        self.fit_mode = FitMode::Fit;
        self.pending_fit = None;
    }

    /// Файл переименован на диске: обновить путь у активного/ожидающего
    /// буфера (пиксели не трогаются - Arc, рендер не прерывается).
    pub fn update_file_version(&mut self, version: crate::files::FileVersion) {
        if let Some(img) = self.active_or_pending_mut() {
            let previous = ImageUploadKey::from(&*img);
            img.file_version = Some(version);
            let updated = ImageUploadKey::from(&*img);
            // Publication changes the version of the already-displayed
            // pixels; do not relabel an unrelated pending/old texture.
            if self.uploaded_key.as_ref() == Some(&previous) {
                self.uploaded_key = Some(updated);
            }
        }
    }

    pub fn update_path(&mut self, path: &str) {
        if let Some(a) = self.active.as_mut() {
            a.path = path.to_string();
        }
        if let Some(p) = self.pending.as_mut() {
            p.path = path.to_string();
        }
        if let Some(key) = self.uploaded_key.as_mut() {
            key.path = path.to_string();
        }
    }

    /// Проверить, является ли текущее активное или ожидающее изображение экранным прокси.
    pub fn is_proxy(&self) -> bool {
        self.active.as_ref().map(|a| a.is_proxy).unwrap_or(false)
            || self.pending.as_ref().map(|p| p.is_proxy).unwrap_or(false)
    }

    /// Ссылка на текущее активное или ожидающее изображение.
    #[allow(dead_code)]
    pub fn active_image(&self) -> Option<&DecodedImage> {
        self.pending.as_ref().or(self.active.as_ref())
    }

    /// Бесшовное обновление экранного прокси до полного разрешения.
    /// Не сбрасывает зум, панорамирование, кроп и цветокоррекцию.
    pub fn upgrade_to_full(&mut self, mut full: DecodedImage) {
        let is_same = self.active_or_pending().is_some_and(|a| {
            a.is_proxy && a.same_pixels(&full) && a.width == full.width && a.height == full.height
        });
        if is_same {
            if self.bg_thumb.is_none() {
                self.set_bg_thumb(full.bg_thumb.take());
            }
            if self.hist_thumb.is_none() {
                self.hist_thumb = full.hist_thumb.take();
            }
            self.pending = Some(full);
        }
    }

    /// Сброс состояния редактора (новый файл / полный сброс правок).
    fn reset_edit_state(&mut self) {
        self.view = View::default();
        self.crop = None;
        self.set_color(ColorAdjustment::default());
        self.straighten = 0.0;
        self.straighten_auto = true;
        self.fit_mode = FitMode::Fit;
        self.pending_fit = None;
    }

    /// Очистить пасс (переключение с обложки на трек без обложки): рендерится
    /// только фоновая заливка.
    pub fn clear(&mut self) {
        self.pending = None;
        self.active = None;
        self.is_cover_mode = false;
        self.reset_edit_state();
        self.uploaded_key = None;
        self.set_bg_thumb(None);
        self.hist_thumb = None;
    }

    /// Есть ли изображение для рендера (для UI: курсор, HUD).
    pub fn has_image(&self) -> bool {
        self.pending.is_some() || self.active.is_some()
    }

    /// Снимок характеристик активного изображения (панель «ⓘ»; UI-поток,
    /// без обращений к диску - всё уже прочитано рабочим потоком). Число
    /// тайлов считается по той же сетке, что и в `render` (tile_rects).
    /// Если кадр ещё не прошёл первый рендер, берётся pending: панель может
    /// открыться между декодированием и первым AfterRendering, а метаданные
    /// у active/pending совпадают.
    pub fn info_snapshot(&self) -> Option<ImageInfoSnapshot> {
        let a = self.active_or_pending()?;
        let (width, height) = (a.width, a.height);
        let tiles = self.tiles_count_grid(width, height);
        Some(ImageInfoSnapshot {
            width,
            height,
            hdr: a.hdr,
            bit_depth: a.bit_depth,
            file_size: a.file_size,
            format: a.format.clone(),
            tiles: tiles as u32,
            exif: a.exif.clone(),
            channels: a.meta.channels.clone(),
            alpha: a.meta.alpha,
            icc_name: a.meta.icc_name.clone(),
            mtime: a.meta.mtime.clone(),
            signature: a.meta.signature.clone(),
        })
    }

    /// Число тайлов сетки для изображения `width × height` (по лимиту GL;
    /// pl-лимит учтён в ensure_uploaded - для UI-подсчёта достаточно).
    /// Лимит ещё не запрошен (панель открыта до первого кадра) - типичный
    /// максимум 8192, чтобы не считать сетку 1×1 px.
    fn tiles_count_grid(&self, width: u32, height: u32) -> usize {
        let max = if self.max_tex_size > 0 {
            self.max_tex_size
        } else {
            8192
        };
        tile_rects(width, height, max).map_or(1, |t| t.len())
    }

    // ---- Состояние редактора: сеттеры/геттеры (UI-поток) ----

    /// Кроп в пространстве буфера.
    pub fn crop(&self) -> Option<Rect> {
        self.crop
    }

    pub fn set_crop(&mut self, rect: Option<Rect>) {
        self.crop = rect.filter(|r| !r.is_empty());
    }

    pub fn color(&self) -> ColorAdjustment {
        self.color
    }

    pub fn set_color(&mut self, c: ColorAdjustment) {
        self.color = c;
    }

    /// Произвольный поворот (выравнивание горизонта), градусы −45..45.
    pub fn straighten(&self) -> f32 {
        self.straighten
    }

    /// Автообрезка углов включена.
    pub fn straighten_auto(&self) -> bool {
        self.straighten_auto
    }

    pub fn set_straighten(&mut self, deg: f32, auto: bool) {
        self.straighten = deg.clamp(-45.0, 45.0);
        self.straighten_auto = auto;
    }

    /// Автообрезка покрывает кадр как при экспорте, независимо от размера окна.
    pub fn auto_crop_zoom(&self) -> f32 {
        if !self.straighten_auto || self.straighten.abs() < 1e-4 {
            return 1.0;
        }
        let (dw, dh) = self.display_dims();
        if dw == 0 || dh == 0 {
            return 1.0;
        }
        super::image_edit::rotate_cover_zoom_ext(dw as f32, dh as f32, self.straighten)
    }

    /// Активен ли GPU-пасс трансформации (цветокоррекция или поворот).
    fn transform_needed(&self) -> bool {
        !self.color.is_neutral()
            || self.straighten.abs() > 1e-4
            || self.active.as_ref().is_some_and(|image| image.meta.alpha)
    }

    /// Миниатюра гистограммы активного изображения (UI-поток; для compare -
    /// редактор берёт миниатюру оригинала из собственного снапшота).
    pub fn hist_thumb(&self) -> Option<Arc<HistThumb>> {
        self.hist_thumb.clone()
    }

    /// Пипетка: цвет пикселя под курсором окна (физ. px, y вниз) с учётом
    /// зума/пана/поворота/кропа и текущей коррекции. RGBA8 (0..255).
    pub fn pixel_at(&mut self, win_x: f32, win_y: f32) -> Option<[u8; 4]> {
        let (ix, iy) = self.window_to_image(win_x, win_y)?;
        let color = self.color;
        let a = self.active_or_pending_mut()?;
        if a.is_proxy || !a.has_cpu_pixels() {
            return None;
        }
        let pixels = Arc::clone(&a.pixels);
        super::image_edit::sample_pixel(&pixels, a.width, a.height, ix, iy, &color)
    }

    /// Фрагмент 7×7 отображаемого изображения вокруг курсора - живая лупа
    /// пипетки. Пиксели с применённой цветокоррекцией (как на экране);
    /// клетки вне кадра прозрачны.
    pub fn magnifier_at(
        &mut self,
        win_x: f32,
        win_y: f32,
    ) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
        const SIDE: i32 = 7;
        let (ix, iy) = self.window_to_image(win_x, win_y)?;
        let color = self.color;
        let a = self.active_or_pending_mut()?;
        if a.is_proxy || !a.has_cpu_pixels() {
            return None;
        }
        let pixels = Arc::clone(&a.pixels);
        let (w, h) = (a.width, a.height);
        let mut buf = slint::SharedPixelBuffer::new(SIDE as u32, SIDE as u32);
        let cells = buf.make_mut_slice();
        for j in 0..SIDE {
            for i in 0..SIDE {
                let px = super::image_edit::sample_pixel(
                    &pixels,
                    w,
                    h,
                    ix + (i - SIDE / 2) as f32,
                    iy + (j - SIDE / 2) as f32,
                    &color,
                )
                .map(|[r, g, b, a]| slint::Rgba8Pixel::new(r, g, b, a))
                .unwrap_or_default();
                cells[(j * SIDE + i) as usize] = px;
            }
        }
        Some(buf)
    }

    pub fn fit_mode(&self) -> FitMode {
        self.fit_mode
    }

    /// Размеры отображаемой области (кроп либо весь буфер).
    pub fn display_dims(&self) -> (u32, u32) {
        let Some(a) = self.active_or_pending() else {
            return (0, 0);
        };
        if let Some(c) = self.crop {
            (c.w, c.h)
        } else {
            (a.width, a.height)
        }
    }

    /// Свежайший кадр: pending (ещё не отрисованный) приоритетнее active -
    /// снапшоты редактора должны видеть буфер после последней правки.
    fn active_or_pending(&self) -> Option<&DecodedImage> {
        self.pending.as_ref().or(self.active.as_ref())
    }

    /// Свежайший кадр (мутабельно): pending приоритетнее active.
    fn active_or_pending_mut(&mut self) -> Option<&mut DecodedImage> {
        if self.pending.is_some() {
            self.pending.as_mut()
        } else {
            self.active.as_mut()
        }
    }

    /// Гарантировать наличие CPU-пикселей активного кадра (ленивая подгрузка с диска).
    #[allow(dead_code)]
    pub fn ensure_active_cpu_pixels(&mut self) -> anyhow::Result<Arc<Pixels>> {
        let a = self
            .active_or_pending_mut()
            .ok_or_else(|| anyhow::anyhow!("нет активного изображения"))?;
        a.ensure_cpu_pixels()
    }

    /// Сменить режим вписывания (Fit/Fill/1:1). Если окно ещё не отрисовалось,
    /// применение откладывается до первого кадра (`pending_fit`).
    pub fn set_fit_mode(&mut self, mode: FitMode) {
        self.fit_mode = mode;
        self.pending_fit = None;
        let Some((win_w, win_h)) = self.last_viewport else {
            if mode != FitMode::Fit {
                self.pending_fit = Some(mode);
            }
            self.view = View::default();
            return;
        };
        let (dw, dh) = self.display_dims();
        let fit = fit_scale(dw, dh, win_w, win_h);
        self.view = match mode {
            FitMode::Fit => View::default(),
            FitMode::Fill => {
                let zoom = f32::max(win_w / dw.max(1) as f32, win_h / dh.max(1) as f32)
                    / fit.max(f32::EPSILON);
                View {
                    zoom: zoom.clamp(MIN_ZOOM, MAX_ZOOM),
                    pan_x: 0.0,
                    pan_y: 0.0,
                }
            }
            FitMode::Percent => View {
                zoom: (1.0 / fit.max(f32::EPSILON)).clamp(MIN_ZOOM, MAX_ZOOM),
                pan_x: 0.0,
                pan_y: 0.0,
            },
        };
    }

    /// Точный масштаб по проценту (индикатор масштаба: «150» + Enter):
    /// зум = (p/100) / fit_scale, пан сбрасывается в центр.
    pub fn set_zoom_percent(&mut self, percent: f32) {
        let Some((win_w, win_h)) = self.last_viewport else {
            return;
        };
        let (dw, dh) = self.display_dims();
        if dw == 0 || dh == 0 {
            return;
        }
        let fit = fit_scale(dw, dh, win_w, win_h);
        let zoom = (percent / 100.0 / fit.max(f32::EPSILON)).clamp(MIN_ZOOM, MAX_ZOOM);
        self.view = View {
            zoom,
            pan_x: 0.0,
            pan_y: 0.0,
        };
        self.fit_mode = FitMode::Percent;
    }

    /// Текущее состояние редактора одним снапшотом (для undo-стека).
    /// Берётся active либо pending (кадр может быть ещё не отрисован).
    pub fn edit_snapshot(&self) -> Option<EditSnapshot> {
        let img = self.active_or_pending()?;
        if img.format == "PREVIEW" || img.path == "cover-art" {
            return None;
        }
        Some(EditSnapshot {
            img: img.clone(),
            crop: self.crop,
            color: self.color,
            fit_mode: self.fit_mode,
            straighten: self.straighten,
            straighten_auto: self.straighten_auto,
            // Ориентация буфера известна редактору - он дозаполнит поле.
            buffer_orient: Orientation::default(),
        })
    }

    /// Восстановить состояние редактора из снапшота (undo / сброс правок / До-После).
    pub fn restore_edit(&mut self, snap: EditSnapshot) {
        let same_img = self
            .active_or_pending()
            .is_some_and(|a| a.same_pixels(&snap.img));
        if !same_img {
            self.set_edited(snap.img);
        }
        self.crop = snap.crop;
        self.set_color(snap.color);
        self.straighten = snap.straighten;
        self.straighten_auto = snap.straighten_auto;
        self.fit_mode = snap.fit_mode;
    }

    /// Окно (физические пиксели, y вниз) → пиксель отображаемой области
    /// (float, буферное пространство с учётом кропа). Инверсия GPU-маппинга:
    /// зум/пан + произвольный поворот + зум автообрезки. Для пипетки и
    /// кроп-драгов.
    pub fn window_to_image(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let (win_w, win_h) = self.last_viewport?;
        if win_w <= 0.0 || win_h <= 0.0 {
            return None;
        }
        let (dw, dh) = self.display_dims();
        if dw == 0 || dh == 0 {
            return None;
        }
        let (dx, dy, scale) = self.view.dest_rect(dw, dh, win_w, win_h);
        let zoom = self.auto_crop_zoom();
        let (cx, cy) = (dx + dw as f32 * scale / 2.0, dy + dh as f32 * scale / 2.0);
        // Инверсия: поворот по часовой на θ (экран, y вниз) → R_s(−θ).
        let t = self.straighten.to_radians();
        let (c, s) = (t.cos(), t.sin());
        let (ddx, ddy) = (x - cx, y - cy);
        let k = scale * zoom;
        let (ix, iy) = ((c * ddx + s * ddy) / k, (-s * ddx + c * ddy) / k);
        let (cx_off, cy_off) = self.crop_origin();
        Some((dw as f32 / 2.0 + ix + cx_off, dh as f32 / 2.0 + iy + cy_off))
    }

    // ---- Ввод: зум / панорамирование ----

    /// Плавный зум колесом мыши: `factor` - множитель масштаба,
    /// (`cx`, `cy`) - курсор в физических пикселях окна (точка зума).
    pub fn zoom_at(&mut self, factor: f32, cx: f32, cy: f32) {
        let Some(_active) = self.active_or_pending() else {
            return;
        };
        let new_zoom = (self.view.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let (win_w, win_h) = match self.last_viewport {
            Some((w, h)) if w > 0.0 && h > 0.0 => (w, h),
            // Окно ещё не рендерилось - меняем только зум, пан останется 0.
            _ => {
                self.view.zoom = new_zoom;
                return;
            }
        };
        let (dw, dh) = self.display_dims();
        let (dx, dy, scale) = self.view.dest_rect(dw, dh, win_w, win_h);
        // Пиксель изображения под курсором - остаётся под курсором после зума.
        let ix = (cx - dx) / scale;
        let iy = (cy - dy) / scale;
        let new_scale = fit_scale(dw, dh, win_w, win_h) * new_zoom;
        let dx2 = cx - ix * new_scale;
        let dy2 = cy - iy * new_scale;
        self.view = View {
            zoom: new_zoom,
            pan_x: dx2 + dw as f32 * new_scale / 2.0 - win_w / 2.0,
            pan_y: dy2 + dh as f32 * new_scale / 2.0 - win_h / 2.0,
        };
        self.fit_mode = FitMode::Percent;
    }

    /// Панорамирование перетаскиванием (`dx`, `dy` - физические пиксели).
    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        if self.has_image() {
            self.view.pan_x += dx;
            self.view.pan_y += dy;
        }
    }

    /// Сброс вида: aspect-fit по центру (двойной клик).
    pub fn reset_view(&mut self) {
        self.view = View::default();
        self.fit_mode = FitMode::Fit;
        self.pending_fit = None;
    }

    /// Маппинг отображаемой области в окно (для crop-оверлея UI):
    /// `(dx, dy, scale)` в физических пикселях - начало области и масштаб
    /// (физ. пиксель окна на пиксель изображения). Точка отображаемой
    /// области (px, py) → окно: (dx + (px − crop_x)·scale, dy + …).
    pub fn display_mapping(&self) -> Option<(f32, f32, f32)> {
        let (win_w, win_h) = self.last_viewport?;
        if win_w <= 0.0 || win_h <= 0.0 {
            return None;
        }
        let (dw, dh) = self.display_dims();
        let (dx, dy, scale) = self.view.dest_rect(dw, dh, win_w, win_h);
        Some((dx, dy, scale))
    }

    pub fn last_upload_duration(&self) -> Option<Duration> {
        self.last_upload_duration
    }

    /// Освободить GL-ресурсы стекла/фона (вызывается из RenderingTeardown).
    pub fn destroy_gfx(&mut self, gl: &glow::Context) {
        // SAFETY: контекст current; ресурсы принадлежат GlassGfx.
        unsafe { self.gfx.destroy(gl) };
    }

    pub fn release_pending(&mut self, gl: &glow::Context) {
        if self.active.is_none() && (!self.tiles.is_empty() || self.bg_thumb_tex.is_some()) {
            let _guard = GlStateGuard::new(gl);
            self.destroy_tex();
        }
    }

    pub fn teardown(&mut self) {
        self.destroy_tex();
        self.gpu = None;
    }

    /// Освободить все текстуры изображения (teardown / пересоздание).
    pub fn destroy_tex(&mut self) {
        for tile in self.tiles.drain(..) {
            let mut tex = tile.tex;
            if let Some(gpu) = self.gpu {
                // SAFETY: `tex` - единственная обёртка pl_tex для этой текстуры.
                unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
            }
        }
        if let (Some(gpu), Some(tex)) = (self.gpu, self.bg_thumb_tex.take()) {
            // SAFETY: единственная обёртка текстуры миниатюры.
            unsafe { placebo::pl_tex_destroy(gpu, &mut { tex }) };
        }
        self.uploaded_key = None;
    }

    /// Смещение начала кропа в ориентированном пространстве (0,0 без кропа).
    pub fn crop_origin(&self) -> (f32, f32) {
        self.crop.map_or((0.0, 0.0), |c| (c.x as f32, c.y as f32))
    }

    /// Рендер текущего изображения через libplacebo. Возвращает `true`,
    /// если кадр был отрисован; `false` - пустое состояние (фон уже залит).
    ///
    /// Вызывается только из `RenderingState::BeforeRendering` (GL current).
    ///
    /// Пайплайн: если включён фон (Blur/Checker/Custom) или есть стеклянные
    /// панели - кадр рендерится в промежуточную сцену (GlassGfx), фон
    /// подкладывается под тайлы, затем сцена композитится на экран и в
    /// прямоугольниках панелей рисуется размытая копия. Простой путь
    /// (Тёмный фон без панелей) не менялся: рендер сразу на экран.
    pub fn render(&mut self, ctx: &PlaceboContext, gl: &glow::Context) -> anyhow::Result<bool> {
        let gpu = ctx.gpu;

        // Кадр-страж: сохранить состояние FemtoVG, выключить scissor/blend;
        // на выходе - восстановить всё обратно.
        let guard = GlStateGuard::new(gl);

        let viewport = guard.viewport();
        let fbo = guard.current_fbo();
        let (vp_w, vp_h) = (viewport[2], viewport[3]);

        if self.gpu.is_none() {
            self.gpu = Some(gpu);
        }

        // Смена изображения: pending -> active, текстуры пересоздаются.
        if let Some(img) = self.pending.take() {
            self.destroy_tex();
            self.active = Some(img);
            self.uploaded_key = None;
        }

        // Физический размер фреймбуфера == GL_VIEWPORT (FemtoVG выставляет
        // его в физических пикселях поверхности); scale_factor уже учтён.
        if vp_w <= 0 || vp_h <= 0 {
            anyhow::bail!("GL_VIEWPORT нулевой ({vp_w}x{vp_h}), кадр пропущен");
        }
        let (win_w, win_h) = (vp_w as f32, vp_h as f32);
        self.last_viewport = Some((win_w, win_h));

        // Отложенный режим вписывания (окно было не готово на момент клика).
        if let Some(mode) = self.pending_fit.take() {
            self.set_fit_mode(mode);
        }

        if self.active.is_none() {
            // Пустое состояние: фон по выбранному режиму (на Wayland без
            // непрозрачной заливки окно становится «стеклом»).
            self.draw_background(ctx, gl, vp_w, vp_h, None)?;
            tracing::debug!(
                target: "render",
                fbo,
                viewport_w = vp_w,
                viewport_h = vp_h,
                "BeforeRendering: пустое состояние - фон залит"
            );
            return Ok(false);
        }

        self.ensure_uploaded(gpu)?;

        let hdr = self.active.as_ref().expect("проверено выше").hdr;
        let glass = core::mem::take(&mut self.pending_glass);
        // Пасс трансформации (цвет/резкость/виньетка/поворот) требует сцену:
        // тайлы идут в прозрачный слой, результат смешивается поверх фона.
        let scene_needed = !matches!(self.display_background(), BgMode::Dark)
            || !glass.is_empty()
            || self.transform_needed();

        let (target_rt, screen_fbo) = if scene_needed {
            // Промежуточная сцена: рендер туда, композит на экран в конце.
            self.gfx.ensure(gl, vp_w, vp_h)?;
            // SAFETY: контекст current (BeforeRendering); GlStateGuard
            // восстановит состояние FemtoVG на выходе.
            unsafe { self.gfx.bind_scene(gl) };
            let rt = self.gfx.scene_target().expect("ensure создал сцену");
            (rt, fbo)
        } else {
            // Простой путь: экран.
            (
                RenderTarget {
                    texture: 0,
                    fbo: fbo.max(0) as u32,
                    w: vp_w,
                    h: vp_h,
                },
                fbo,
            )
        };

        // Фон (letterbox вокруг изображения) - в сцену. При активном пассе
        // тайлы рендерятся в ОТДЕЛЬНЫЙ прозрачный слой (image_rt): поворот
        // не должен вращать фон, а пустые углы остаются фоном.
        self.draw_background(ctx, gl, vp_w, vp_h, Some(target_rt))?;

        let transform = self.transform_needed();
        let tile_target = if transform {
            // SAFETY: контекст current; очистка прозрачным перед тайлами.
            unsafe { self.gfx.begin_image_pass(gl) };
            self.gfx.image_target().expect("ensure создал image_rt")
        } else {
            target_rt
        };

        // Обёртка таргета (texture=0 => FBO-only wrap; формат libplacebo
        // инферирует из attachment, iformat задан для полноты).
        let mut target_tex: placebo::pl_tex = unsafe {
            placebo::pl_opengl_wrap(
                gpu,
                &placebo::pl_opengl_wrap_params {
                    texture: tile_target.texture,
                    framebuffer: tile_target.fbo,
                    width: tile_target.w,
                    height: tile_target.h,
                    depth: 0,
                    target: 0,
                    iformat: GL_RGBA8,
                },
            )
        };
        anyhow::ensure!(
            !target_tex.is_null(),
            "pl_opengl_wrap(fbo={}, {}x{}) вернул NULL",
            target_rt.fbo,
            target_rt.w,
            target_rt.h
        );

        let (dw, dh) = self.display_dims();
        let (dx, dy, scale) = self.view.dest_rect(dw, dh, win_w, win_h);
        let (cx_off, cy_off) = self.crop_origin();

        // Отображаемая область в окне - для отсечения тайлов и diagnostics.
        let disp_x0 = dx;
        let disp_y0 = dy;
        let disp_x1 = dx + dw as f32 * scale;
        let disp_y1 = dy + dh as f32 * scale;

        // Цветокоррекция выполняется нашим GPU-пассом (gfx.rs, uniform'ы,
        // формулы идентичны CPU-экспорту) - libplacebo рендерит без правок.
        let color_ptr = std::ptr::null();

        // skip_target_clearing ОБЯЗАТЕЛЕН для многотайлового рендера:
        // pl_render_image с border=PL_CLEAR_COLOR вызывает pl_tex_clear на
        // ВСЁМ фреймбуфере перед каждым тайлом - оставался бы виден только
        // последний. Фон (letterbox) уже залит нашим draw_background выше.
        let params = placebo::pl_render_params {
            // Zero initialization selects PL_CLEAR_COLOR on API 7.
            background_color: [CLEAR_COLOR[0], CLEAR_COLOR[1], CLEAR_COLOR[2]],
            // Preserve coverage until the final blend over the selected background.
            background_transparency: if transform { 1.0 } else { 0.0 },
            skip_target_clearing: true,
            color_adjustment: color_ptr,
            ..unsafe { zeroed() }
        };

        // Отображаемая область в пространстве буфера: кроп либо весь кадр.
        let (buf_w, buf_h) = {
            let a = self.active.as_ref().expect("проверено выше");
            (a.width, a.height)
        };
        let view_rect = self.crop.unwrap_or(Rect {
            x: 0,
            y: 0,
            w: buf_w,
            h: buf_h,
        });
        let (crop_scale_x, crop_scale_y) = if let Some(a) = self.active.as_ref()
            && a.is_proxy
        {
            (
                a.proxy_width as f32 / a.width as f32,
                a.proxy_height as f32 / a.height as f32,
            )
        } else {
            (1.0, 1.0)
        };

        if self.is_cover_mode {
            unsafe { placebo::pl_tex_destroy(gpu, &mut target_tex) };
            if scene_needed {
                unsafe {
                    self.gfx
                        .blur_and_composite(gl, screen_fbo, vp_w, vp_h, &glass);
                }
            }
            drop(guard);
            return Ok(true);
        }

        let mut rendered = 0usize;
        for tile in &self.tiles {
            // Часть тайла внутри отображаемой области (кроп отсекает источник).
            let src_x0 = tile.rect.x.max(view_rect.x);
            let src_y0 = tile.rect.y.max(view_rect.y);
            let src_x1 = (tile.rect.x + tile.rect.w).min(view_rect.x + view_rect.w);
            let src_y1 = (tile.rect.y + tile.rect.h).min(view_rect.y + view_rect.h);
            if src_x1 <= src_x0 || src_y1 <= src_y0 {
                continue; // тайл целиком вне кропа
            }
            // Прямоугольник этой части в окне (физ. пиксели, y вниз).
            let x0 = dx + (src_x0 as f32 - cx_off) * scale;
            let y0 = dy + (src_y0 as f32 - cy_off) * scale;
            let x1 = dx + (src_x1 as f32 - cx_off) * scale;
            let y1 = dy + (src_y1 as f32 - cy_off) * scale;
            // Отсечение по видимой области окна - только для culling'а.
            let vis_x0 = x0.max(0.0);
            let vis_y0 = y0.max(0.0);
            let vis_x1 = x1.min(win_w);
            let vis_y1 = y1.min(win_h);
            if vis_x1 - vis_x0 < 0.5 || vis_y1 - vis_y0 < 0.5 {
                continue; // часть тайла целиком вне окна
            }

            let image = placebo::pl_frame {
                num_planes: 1,
                planes: [
                    placebo::pl_plane {
                        texture: tile.tex,
                        flipped: false,
                        components: 4,
                        component_mapping: [0, 1, 2, 3],
                        address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                        shift_x: 0.0,
                        shift_y: 0.0,
                    },
                    unsafe { zeroed() },
                    unsafe { zeroed() },
                    unsafe { zeroed() },
                ],
                repr: placebo::pl_color_repr {
                    sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                    levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                    alpha: placebo::pl_alpha_mode_PL_ALPHA_INDEPENDENT,
                    ..unsafe { zeroed() }
                },
                color: frame_color_space(hdr),
                // ВАЖНО: crop задаётся В КООРДИНАТАХ ТЕКСТУРЫ тайла (заголовок
                // libplacebo: «relative to the reference plane's dimensions»),
                // а не изображения - crop в пространстве кадра для тайлов с
                // ненулевым x/y выходил за границы текстуры и давал мусор.
                crop: placebo::pl_rect2df {
                    x0: (src_x0 - tile.rect.x) as f32 * crop_scale_x,
                    y0: (src_y0 - tile.rect.y) as f32 * crop_scale_y,
                    x1: (src_x1 - tile.rect.x) as f32 * crop_scale_x,
                    y1: (src_y1 - tile.rect.y) as f32 * crop_scale_y,
                },
                rotation: 0,
                ..unsafe { zeroed() }
            };

            let target = placebo::pl_frame {
                num_planes: 1,
                planes: [
                    placebo::pl_plane {
                        texture: target_tex,
                        // GL-фреймбуфер: origin снизу-слева => цель «перевёрнута»
                        // относительно конвенции libplacebo (0,0 = верх-лево).
                        flipped: true,
                        components: 4,
                        component_mapping: [0, 1, 2, 3],
                        address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                        shift_x: 0.0,
                        shift_y: 0.0,
                    },
                    unsafe { zeroed() },
                    unsafe { zeroed() },
                    unsafe { zeroed() },
                ],
                repr: placebo::pl_color_repr {
                    sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                    levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                    alpha: placebo::pl_alpha_mode_PL_ALPHA_PREMULTIPLIED,
                    ..unsafe { zeroed() }
                },
                color: frame_color_space(hdr),
                // ВАЖНО: crop передаётся НЕобрезанным (в том числе за
                // границами канваса) - libplacebo сам клампит к фреймбуферу
                // и ретро-корректирует src-рект; ручная обрезка здесь давала
                // растяжение всего тайла в видимую часть.
                crop: placebo::pl_rect2df { x0, y0, x1, y1 },
                rotation: 0,
                ..unsafe { zeroed() }
            };

            // Проверяем возвращаемый bool! Подробности ошибки libplacebo
            // напишет сам - C-коллбэк pl_log_params прокидывает их в tracing.
            let ok = unsafe { placebo::pl_render_image(ctx.renderer, &image, &target, &params) };
            if ok {
                rendered += 1;
            } else {
                tracing::error!(
                    target: "render",
                    tile_x = tile.rect.x,
                    tile_y = tile.rect.y,
                    "pl_render_image вернул false для тайла (см. лог libplacebo выше)"
                );
            }
        }

        // Обёрнутую target-текстуру уничтожаем после каждого кадра (ресайз
        // окна меняет FBO/размеры - на следующем кадре обёртка пересоздаётся).
        unsafe { placebo::pl_tex_destroy(gpu, &mut target_tex) };

        if rendered == 0
            && !self.tiles.is_empty()
            && disp_x1 > 0.0
            && disp_y1 > 0.0
            && disp_x0 < win_w
            && disp_y0 < win_h
        {
            anyhow::bail!("ни один тайл не отрисован (см. лог libplacebo выше)");
        }

        // Пасс трансформации: слой тайлов (прозрачный) → сцена поверх фона.
        // Все параметры - uniform'ы (glUniform1f), шейдер не перекомпилируется.
        if transform {
            let (dw, dh) = self.display_dims();
            let zoom = self.auto_crop_zoom();
            let unis = super::gfx::TransformUniforms {
                exposure: self.color.exposure,
                brightness: self.color.brightness,
                contrast: self.color.contrast,
                saturation: self.color.saturation,
                gamma: self.color.gamma,
                shadows: self.color.shadows,
                highlights: self.color.highlights,
                temperature: self.color.temperature,
                tint: self.color.tint,
                sharpen: self.color.sharpen,
                filter: self.color.filter,
                vignette: 4.0 * self.color.vignette
                    / ((dw as f32 * scale).powi(2) + (dh as f32 * scale).powi(2)).max(f32::EPSILON),
                straighten_deg: self.straighten,
                zoom,
                win_h,
                center_x: dx + dw as f32 * scale / 2.0,
                center_y: dy + dh as f32 * scale / 2.0,
            };
            // SAFETY: контекст current; blend восстанавливает GlStateGuard.
            unsafe { self.gfx.apply_transform(gl, &unis) };
        }

        // Композит сцены на экран: резкий кадр целиком + размытая копия в
        // прямоугольниках стеклянных панелей.
        if scene_needed {
            // SAFETY: контекст current; состояние восстановит GlStateGuard.
            unsafe {
                self.gfx
                    .blur_and_composite(gl, screen_fbo, vp_w, vp_h, &glass);
            }
        }

        drop(guard);
        Ok(rendered > 0)
    }

    /// Залить фон (letterbox) текущего FBO по выбранному режиму.
    /// `target` - None для пустого состояния (рендер в текущий FBO).
    fn draw_background(
        &mut self,
        ctx: &PlaceboContext,
        gl: &glow::Context,
        vp_w: i32,
        vp_h: i32,
        target: Option<RenderTarget>,
    ) -> anyhow::Result<()> {
        match self.display_background() {
            BgMode::Dark => {
                // SAFETY: контекст current; обычная заливка.
                unsafe {
                    gl.clear_color(
                        CLEAR_COLOR[0],
                        CLEAR_COLOR[1],
                        CLEAR_COLOR[2],
                        CLEAR_COLOR[3],
                    );
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
            }
            BgMode::Custom { r, g, b } => {
                // SAFETY: контекст current; обычная заливка.
                unsafe {
                    gl.clear_color(r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), 1.0);
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
            }
            BgMode::Checker => {
                // ensure - безопасная функция (защёлкивает сам); рисование
                // требует current-контекст, состояние восстановит GlStateGuard.
                self.gfx.ensure(gl, vp_w, vp_h)?;
                // SAFETY: контекст current; программа/VAO наши.
                unsafe { self.gfx.draw_checkerboard(gl, 12.0) };
            }
            BgMode::Blur => {
                // Размытая копия изображения (cover) + затемнение. Без
                // миниатюры - тёмный фон (миниатюра могла не построиться).
                // Arc-клон: снимает конфликт заёмов с ensure_thumb_tex.
                let Some(thumb) = self.bg_thumb.clone() else {
                    // SAFETY: контекст current; обычная заливка.
                    unsafe {
                        gl.clear_color(
                            CLEAR_COLOR[0],
                            CLEAR_COLOR[1],
                            CLEAR_COLOR[2],
                            CLEAR_COLOR[3],
                        );
                        gl.clear(glow::COLOR_BUFFER_BIT);
                    }
                    return Ok(());
                };
                let gpu = ctx.gpu;
                let tex = self.ensure_thumb_tex(gpu, &thumb)?;
                // Cover-кроп источника: миниатюра заполняет окно целиком.
                let (tw, th) = (thumb.width as f32, thumb.height as f32);
                let win_aspect = vp_w as f32 / vp_h.max(1) as f32;
                let (sx0, sy0, sx1, sy1) = if tw / th > win_aspect {
                    let w = th * win_aspect;
                    ((tw - w) / 2.0, 0.0, (tw + w) / 2.0, th)
                } else {
                    let h = tw / win_aspect;
                    (0.0, (th - h) / 2.0, tw, (th + h) / 2.0)
                };
                // Затемнение ~0.42 через brightness пл_render_params.
                // ВАЖНО: остальные поля нейтральные (contrast=0 давал чистый
                // чёрный - вычитание всей картинки в ноль).
                let bg_adj = placebo::pl_color_adjustment {
                    brightness: -0.42,
                    contrast: 1.0,
                    saturation: 1.0,
                    hue: 0.0,
                    gamma: 1.0,
                    temperature: 0.0,
                };
                let params = placebo::pl_render_params {
                    // Zero initialization selects PL_CLEAR_COLOR on API 7.
                    background_color: [CLEAR_COLOR[0], CLEAR_COLOR[1], CLEAR_COLOR[2]],
                    background_transparency: 0.0,
                    skip_target_clearing: true,
                    color_adjustment: &bg_adj,
                    ..unsafe { zeroed() }
                };
                let image = placebo::pl_frame {
                    num_planes: 1,
                    planes: [
                        placebo::pl_plane {
                            texture: tex,
                            flipped: false,
                            components: 4,
                            component_mapping: [0, 1, 2, 3],
                            address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                            shift_x: 0.0,
                            shift_y: 0.0,
                        },
                        unsafe { zeroed() },
                        unsafe { zeroed() },
                        unsafe { zeroed() },
                    ],
                    repr: placebo::pl_color_repr {
                        sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                        levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                        alpha: placebo::pl_alpha_mode_PL_ALPHA_INDEPENDENT,
                        ..unsafe { zeroed() }
                    },
                    color: frame_color_space(false),
                    crop: placebo::pl_rect2df {
                        x0: sx0,
                        y0: sy0,
                        x1: sx1,
                        y1: sy1,
                    },
                    rotation: 0,
                    ..unsafe { zeroed() }
                };
                // Таргет: промежуточная сцена либо текущий FBO (пустое
                // состояние). Обёртка уничтожается после отрисовки.
                let rt = target.unwrap_or(RenderTarget {
                    texture: 0,
                    fbo: 0, // заменяется ниже текущим FBO - берём из viewport'а
                    w: vp_w,
                    h: vp_h,
                });
                let fbo = if target.is_some() {
                    rt.fbo
                } else {
                    // SAFETY: чтение текущего FBO (контекст current).
                    let mut cur: i32 = 0;
                    unsafe {
                        gl.get_parameter_i32_slice(
                            glow::DRAW_FRAMEBUFFER_BINDING,
                            core::slice::from_mut(&mut cur),
                        );
                    }
                    cur.max(0) as u32
                };
                let mut target_tex: placebo::pl_tex = unsafe {
                    placebo::pl_opengl_wrap(
                        gpu,
                        &placebo::pl_opengl_wrap_params {
                            texture: rt.texture,
                            framebuffer: fbo,
                            width: rt.w,
                            height: rt.h,
                            depth: 0,
                            target: 0,
                            iformat: GL_RGBA8,
                        },
                    )
                };
                anyhow::ensure!(!target_tex.is_null(), "pl_opengl_wrap фона вернул NULL");
                let target_frame = placebo::pl_frame {
                    num_planes: 1,
                    planes: [
                        placebo::pl_plane {
                            texture: target_tex,
                            flipped: true,
                            components: 4,
                            component_mapping: [0, 1, 2, 3],
                            address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                            shift_x: 0.0,
                            shift_y: 0.0,
                        },
                        unsafe { zeroed() },
                        unsafe { zeroed() },
                        unsafe { zeroed() },
                    ],
                    repr: placebo::pl_color_repr {
                        sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                        levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                        alpha: placebo::pl_alpha_mode_PL_ALPHA_PREMULTIPLIED,
                        ..unsafe { zeroed() }
                    },
                    color: frame_color_space(false),
                    crop: placebo::pl_rect2df {
                        x0: 0.0,
                        y0: 0.0,
                        x1: rt.w as f32,
                        y1: rt.h as f32,
                    },
                    rotation: 0,
                    ..unsafe { zeroed() }
                };
                // Ошибка фона не роняет кадр: остаётся тёмная заливка.
                let ok = unsafe {
                    placebo::pl_render_image(ctx.renderer, &image, &target_frame, &params)
                };
                if !ok {
                    tracing::warn!(target: "render", "пл фона (размытая миниатюра) не отрисовался");
                }
                unsafe { placebo::pl_tex_destroy(gpu, &mut target_tex) };
            }
        }
        Ok(())
    }

    /// Текстура миниатюры фона: ленивая загрузка (одна плоская текстура
    /// ~256px - в кадре только выборки, 0% CPU).
    fn ensure_thumb_tex(
        &mut self,
        gpu: placebo::pl_gpu,
        thumb: &BgThumb,
    ) -> anyhow::Result<placebo::pl_tex> {
        if let Some(tex) = self.bg_thumb_tex {
            return Ok(tex);
        }
        let Pixels::U8(rgba) = thumb.pixels.as_ref() else {
            anyhow::bail!("миниатюра фона не RGBA8");
        };
        let data = placebo::pl_plane_data {
            type_: placebo::pl_fmt_type_PL_FMT_UNORM,
            width: thumb.width as c_int,
            height: thumb.height as c_int,
            component_size: [8, 8, 8, 8],
            component_pad: [0, 0, 0, 0],
            component_map: [0, 1, 2, 3],
            pixel_stride: 4,
            row_stride: thumb.width as usize * 4,
            pixels: rgba.as_ptr().cast::<c_void>(),
            ..unsafe { zeroed() }
        };
        let mut plane = unsafe { zeroed::<placebo::pl_plane>() };
        let mut tex: placebo::pl_tex = core::ptr::null_mut();
        // SAFETY: данные живут до возврата (pl_upload_plane копирует синхронно).
        let ok = unsafe { placebo::pl_upload_plane(gpu, &mut plane, &mut tex, &data) };
        anyhow::ensure!(ok && !tex.is_null(), "загрузка миниатюры фона не удалась");
        self.bg_thumb_tex = Some(tex);
        Ok(tex)
    }

    /// Действующий лимит текстуры: min(GL_MAX_TEXTURE_SIZE, лимит pl_gpu).
    fn effective_max_tex(&self, gpu: placebo::pl_gpu) -> u32 {
        let gl_limit = self.max_tex_size;
        // SAFETY: чтение поля валидного pl_gpu (инвариант PlaceboContext).
        let pl_limit = unsafe { (*gpu).limits.max_tex_2d_dim };
        if gl_limit == 0 {
            pl_limit
        } else {
            gl_limit.min(pl_limit)
        }
    }

    /// Гарантирует, что `self.tiles` содержит актуальные текстуры кадра.
    /// Одно изображение <= лимита - одна текстура; больше - сетка тайлов.
    fn ensure_uploaded(&mut self, gpu: placebo::pl_gpu) -> anyhow::Result<()> {
        // Include source revision and page; equal-sized TIFF pages are not
        // interchangeable, even after CPU pixels have been released.
        let (key, is_proxy, proxy_w, proxy_h, native_w, native_h) = {
            let a = self
                .active
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("ensure_uploaded без активного изображения"))?;
            (
                ImageUploadKey::from(a),
                a.is_proxy,
                a.proxy_width,
                a.proxy_height,
                a.width,
                a.height,
            )
        };
        if self.uploaded_key.as_ref() == Some(&key) && !self.tiles.is_empty() {
            return Ok(());
        }

        let t_upload_start = Instant::now();
        let max_tex = self.effective_max_tex(gpu).max(1);

        // Keep the native revision intact even when the GPU needs RGBA8.
        let mut fallback_pixels = None;
        // Загрузка с одним возможным ретраем: GPU без фильтруемых 16/32-бит
        // форматов получает весь кадр, даунгрейженный в RGBA8.
        'upload: loop {
            self.destroy_tex();
            let native = fallback_pixels.is_none()
                && !matches!(
                    self.active
                        .as_ref()
                        .expect("проверено выше")
                        .pixels
                        .as_ref(),
                    Pixels::U8(_)
                );

            if is_proxy {
                // Экранный прокси (≤2560px) всегда укладывается в один тайл.
                // В текстуру загружаются proxy_w x proxy_h пиксели, но логический
                // rect тайла покрывает весь native кадр: Rect(0, 0, native_w, native_h).
                let upload_rect = Rect::new(0, 0, proxy_w, proxy_h);
                let logical_rect = Rect::new(0, 0, native_w, native_h);
                let uploaded = {
                    let a = self.active.as_ref().expect("проверено выше");
                    Self::upload_tile(gpu, proxy_w, &a.pixels, &upload_rect)
                };
                let tex = uploaded?;
                self.tiles.push(Tile {
                    tex,
                    rect: logical_rect,
                });
            } else {
                let rects = tile_rects(key.width, key.height, max_tex)?;
                for rect in &rects {
                    // Заимствование active - только внутри блока: результат
                    // пушится в self.tiles после его завершения.
                    let uploaded = {
                        let a = self.active.as_ref().expect("проверено выше");
                        Self::upload_tile(
                            gpu,
                            a.width,
                            fallback_pixels.as_ref().unwrap_or(&a.pixels),
                            rect,
                        )
                    };
                    match uploaded {
                        Ok(tex) => self.tiles.push(Tile { tex, rect: *rect }),
                        Err(err) => {
                            if !native {
                                return Err(err);
                            }
                            tracing::warn!(
                                target: "render",
                                error = %err,
                                "загрузка в родной разрядности не удалась - фолбэк в RGBA8"
                            );
                            let fallback = self
                                .active
                                .as_ref()
                                .expect("проверено выше")
                                .pixels
                                .to_rgba8();
                            fallback_pixels = Some(Pixels::U8(fallback));
                            continue 'upload;
                        }
                    }
                }
            }
            break;
        }

        if self.last_upload_duration.is_none() {
            crate::prof::mark_once("image: first upload complete");
        }
        self.uploaded_key = Some(key);
        self.last_upload_duration = Some(t_upload_start.elapsed());
        Ok(())
    }

    /// Загрузка одного тайла (или всего кадра, если rect покрывает его целиком)
    /// в `pl_tex` через `pl_upload_plane`. Данные тайла копируются в компактный
    /// буфер (row_stride == width * bpp): заливка с pitch (row_stride полной
    /// ширины кадра) на части GPU/драйверов давала искажённое содержимое тайлов
    /// (проверено дампами KOMA_DUMP - см. тест generate_diag_patterns).
    fn upload_tile(
        gpu: placebo::pl_gpu,
        image_width: u32,
        pixels: &Pixels,
        rect: &Rect,
    ) -> anyhow::Result<placebo::pl_tex> {
        let unorm = placebo::pl_fmt_type_PL_FMT_UNORM;
        match pixels {
            Pixels::U8(v) => Self::upload_samples(gpu, image_width, v, rect, unorm),
            Pixels::U16(v) => Self::upload_samples(gpu, image_width, v, rect, unorm),
            Pixels::F32(v) => {
                Self::upload_samples(gpu, image_width, v, rect, placebo::pl_fmt_type_PL_FMT_FLOAT)
            }
        }
    }

    fn upload_samples<T: Copy>(
        gpu: placebo::pl_gpu,
        image_width: u32,
        samples: &[T],
        rect: &Rect,
        type_: placebo::pl_fmt_type,
    ) -> anyhow::Result<placebo::pl_tex> {
        let packed = tile_samples(samples, image_width, rect)?;
        let bpp = 4 * size_of::<T>();
        let component_size = [(8 * size_of::<T>()) as c_int; 4];
        let row_stride = rect.w as usize * bpp;
        let data_ptr = packed.as_ptr().cast::<c_void>();

        let data = placebo::pl_plane_data {
            type_,
            width: rect.w as c_int,
            height: rect.h as c_int,
            component_size,
            // Обычные packed RGBA: паддинга нет. Ненулевой component_pad нужен
            // только упакованным форматам (rgb565 и т.п.).
            component_pad: [0, 0, 0, 0],
            component_map: [0, 1, 2, 3],
            pixel_stride: bpp,
            row_stride,
            pixels: data_ptr,
            ..unsafe { zeroed() }
        };
        // `packed` живёт до конца функции: pl_upload_plane копирует данные
        // в текстуру синхронно (glTexSubImage2D), после возврата можно.

        let mut tex: placebo::pl_tex = core::ptr::null_mut();
        let mut plane = unsafe { zeroed::<placebo::pl_plane>() };
        // pl_upload_plane: находит pl_fmt (rgba8/rgba16/rgba32f), создаёт
        // pl_tex (sampleable + host_writable) и выполняет загрузку.
        let ok = unsafe { placebo::pl_upload_plane(gpu, &mut plane, &mut tex, &data) };
        // SAFETY: pl_upload_plane may allocate tex even on failure. Release
        // unsupported formats before the caller retries with RGBA8.
        if !ok || tex.is_null() || plane.texture.is_null() {
            if !tex.is_null() {
                unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
            }
            anyhow::bail!("pl_upload_plane {rect:?} не удался (см. лог libplacebo)");
        }
        let fmt = unsafe { (*tex).params.format };
        if fmt.is_null() || unsafe { (*fmt).caps } & placebo::pl_fmt_caps_PL_FMT_CAP_LINEAR == 0 {
            unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
            anyhow::bail!("формат тайла {rect:?} не поддерживает линейную фильтрацию");
        }

        Ok(tex)
    }
}

/// Borrow full-width RGBA rows and retain typed storage for split tiles.
fn tile_samples<'a, T: Copy>(
    data: &'a [T],
    width: u32,
    rect: &Rect,
) -> anyhow::Result<std::borrow::Cow<'a, [T]>> {
    use std::borrow::Cow;
    anyhow::ensure!(
        !rect.is_empty() && rect.x.checked_add(rect.w).is_some_and(|x| x <= width),
        "invalid tile width"
    );
    let pitch = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("row overflow"))?;
    let end = rect
        .y
        .checked_add(rect.h)
        .and_then(|y| (y as usize).checked_mul(pitch))
        .filter(|&n| n <= data.len())
        .ok_or_else(|| anyhow::anyhow!("truncated tile rows"))?;
    let rows = &data[rect.y as usize * pitch..end];
    if rect.w == width {
        return Ok(Cow::Borrowed(rows));
    }
    let start = rect.x as usize * 4;
    let len = rect.w as usize * 4;
    let mut tile = Vec::with_capacity(len * rect.h as usize);
    for row in rows.chunks_exact(pitch) {
        tile.extend_from_slice(&row[start..start + len]);
    }
    Ok(Cow::Owned(tile))
}

impl Drop for ImagePass {
    fn drop(&mut self) {
        self.destroy_tex();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_same_size_pages_are_read_only_distinct_and_reload_exactly() {
        use image::ImageEncoder;
        use std::io::Write;
        let dir = crate::files::test_dir();
        let path = dir.join("pages.cbz");
        let original = {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, color) in [
                ("folder/10.png", [0u8, 0, 255, 255]),
                ("folder/2.png", [255u8, 0, 0, 255]),
            ] {
                let mut png = Vec::new();
                image::codecs::png::PngEncoder::new(&mut png)
                    .write_image(&color.repeat(2), 2, 1, image::ExtendedColorType::Rgba8)
                    .unwrap();
                writer.start_file(name, options).unwrap();
                writer.write_all(&png).unwrap();
            }
            writer.finish().unwrap().into_inner()
        };
        std::fs::write(&path, &original).unwrap();
        let first = decode_image_file(&path).unwrap();
        let second = decode_image_file_page(&path, 1).unwrap();
        assert!(first.is_archive() && first.is_readonly_document());
        assert_eq!(
            first.document_page(),
            Some(DocumentPage { index: 0, count: 2 })
        );
        assert_eq!(
            second.document_page(),
            Some(DocumentPage { index: 1, count: 2 })
        );
        assert_eq!(
            first.meta.archive_page.as_ref().unwrap().name,
            "folder/2.png"
        );
        assert_eq!(
            second.meta.archive_page.as_ref().unwrap().name,
            "folder/10.png"
        );
        assert_eq!(first.path, crate::router::media_path_text(&path).unwrap());
        assert_eq!((first.width, first.height), (second.width, second.height));
        assert!(!first.same_pixels(&second));
        assert_ne!(ImageUploadKey::from(&first), ImageUploadKey::from(&second));
        let Pixels::U8(first_rgba) = first.pixels.as_ref() else {
            panic!("expected RGBA8")
        };
        let Pixels::U8(second_rgba) = second.pixels.as_ref() else {
            panic!("expected RGBA8")
        };
        assert_eq!(first_rgba, &[255, 0, 0, 255].repeat(2));
        assert_eq!(second_rgba, &[0, 0, 255, 255].repeat(2));
        let mut proxy = second.clone();
        proxy.is_proxy = true;
        let full = proxy.ensure_full_resolution().unwrap();
        let Pixels::U8(full_rgba) = full.as_ref() else {
            panic!("expected RGBA8")
        };
        assert_eq!(full_rgba, second_rgba);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let mut changed = original;
        changed.push(0);
        std::fs::write(&path, changed).unwrap();
        proxy.is_proxy = true;
        assert!(proxy.ensure_full_resolution().is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn archive_decode_rejects_mismatched_nonstatic_or_oversized_header() {
        let mut pixels = Vec::new();
        use image::ImageEncoder;
        image::codecs::png::PngEncoder::new(&mut pixels)
            .write_image(&[255, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        assert!(decode_zune_raster(&pixels, "archive", Some("mismatch.jpg")).is_err());
        let mut animated = pixels.clone();
        // An APNG control chunk is rejected before the still decoder, even
        // when corrupt (the CRC is irrelevant to animation classification).
        animated.splice(
            33..33,
            b"\0\0\0\x08acTL\0\0\0\x01\0\0\0\0\0\0\0\0".iter().copied(),
        );
        assert!(!archive_static_png(&animated));
        assert!(decode_zune_raster(&animated, "archive", Some("animated.png")).is_err());
        // Forge an oversize IHDR with a valid CRC so the header limit, not a
        // deliberately corrupt checksum, rejects it before raster decoding.
        pixels[16..20].copy_from_slice(&16_385u32.to_be_bytes());
        let mut crc = !0u32;
        for &byte in &pixels[12..29] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        pixels[29..33].copy_from_slice(&(!crc).to_be_bytes());
        assert!(decode_zune_raster(&pixels, "archive", Some("large.png")).is_err());
    }

    #[test]
    fn archive_single_entry_is_readonly_even_without_navigation() {
        let mut image = DecodedImage::default();
        image.meta.archive_page = Some(crate::archive::ArchivePage {
            index: 0,
            count: 1,
            ordinal: 1,
            name: "one.jpg".into(),
            crc32: 0,
            compressed_size: 10,
            uncompressed_size: 10,
        });
        assert!(image.is_archive());
        assert!(image.is_readonly_document());
        assert_eq!(
            image.document_page(),
            Some(DocumentPage { index: 0, count: 1 })
        );
    }

    #[test]
    fn tiff_pages_are_distinct_upload_and_pixel_identities() {
        let first = DecodedImage {
            path: "pages.tiff".into(),
            width: 2,
            height: 1,
            bit_depth: 16,
            pixels: Arc::new(Pixels::U16(vec![1; 8])),
            meta: ImageMeta {
                tiff_page: Some(TiffPage { index: 0, count: 2 }),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut second = first.clone();
        second.meta.tiff_page = Some(TiffPage { index: 1, count: 2 });
        assert!(first.same_pixels(&first.clone()));
        // Even aliased storage must not authorize crossing a page boundary.
        assert!(!first.same_pixels(&second));
        assert_ne!(ImageUploadKey::from(&first), ImageUploadKey::from(&second));
        assert_eq!(second.clone().page_index(), 1);
        assert!(second.is_multipage_tiff());
        assert_eq!(DecodedImage::default().page_index(), 0);
        assert!(!DecodedImage::default().is_multipage_tiff());
    }

    #[test]
    fn split_tile_retains_complete_typed_rows() {
        let values = (0..24).collect::<Vec<u16>>();
        let rect = Rect::new(1, 0, 2, 2);
        let expected = [&values[4..12], &values[16..24]].concat();
        assert_eq!(&*tile_samples(&values, 3, &rect).unwrap(), &expected);
        let floats = values.iter().copied().map(f32::from).collect::<Vec<_>>();
        let packed = tile_samples(&floats, 3, &rect).unwrap();
        assert_eq!(&packed[8..], &floats[16..24]);
        assert!(tile_samples(&values[..23], 3, &rect).is_err());
        assert!(tile_samples(&[0_u8; 21], 3, &rect).is_err());
        assert!(tile_samples(&floats, 3, &Rect::new(0, u32::MAX, 1, 1)).is_err());
    }

    #[test]
    fn tile_rects_small_image_single_tile() {
        let rects = tile_rects(100, 80, 4096).unwrap();
        assert_eq!(rects.len(), 1);
        assert_eq!(
            rects[0],
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 80
            }
        );
    }

    #[test]
    fn tile_rects_grid_covers_everything() {
        // 100x70 при лимите 64 -> сетка 2x2 с остаточными тайлами.
        let rects = tile_rects(100, 70, 64).unwrap();
        assert_eq!(rects.len(), 4);
        assert!(rects.contains(&Rect {
            x: 0,
            y: 0,
            w: 64,
            h: 64
        }));
        assert!(rects.contains(&Rect {
            x: 64,
            y: 0,
            w: 36,
            h: 64
        }));
        assert!(rects.contains(&Rect {
            x: 0,
            y: 64,
            w: 64,
            h: 6
        }));
        assert!(rects.contains(&Rect {
            x: 64,
            y: 64,
            w: 36,
            h: 6
        }));

        // Площадь тайлов равна площади изображения, пересечений нет.
        let area: u64 = rects.iter().map(|r| r.w as u64 * r.h as u64).sum();
        assert_eq!(area, 100 * 70);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let overlap_x = a.x < b.x + b.w && b.x < a.x + a.w;
                let overlap_y = a.y < b.y + b.h && b.y < a.y + a.h;
                assert!(
                    !(overlap_x && overlap_y),
                    "тайлы пересекаются: {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn tile_rects_exact_multiple() {
        let rects = tile_rects(128, 256, 64).unwrap();
        assert_eq!(rects.len(), 8);
        assert!(rects.iter().all(|r| r.w <= 64 && r.h <= 64));
    }

    #[test]
    fn tile_rects_rejects_bad_input() {
        assert!(tile_rects(0, 10, 64).is_err());
        assert!(tile_rects(10, 10, 0).is_err());
    }

    /// Реалистичный случай тайлинга > MAX_TEXTURE_SIZE: панорама 9000x6000
    /// на GPU с лимитом 4096 (типичный desktop-лимит GL_MAX_TEXTURE_SIZE).
    #[test]
    fn tile_rects_exceeds_max_texture_size_4096() {
        const MAX: u32 = 4096;
        let rects = tile_rects(9000, 6000, MAX).unwrap();
        // Сетка ceil(9000/4096)=3 x ceil(6000/4096)=2.
        assert_eq!(rects.len(), 6);
        assert!(rects.iter().all(|r| r.w <= MAX && r.h <= MAX));
        // Площадь покрытия точна, тайлы не пересекаются.
        let area: u64 = rects.iter().map(|r| r.w as u64 * r.h as u64).sum();
        assert_eq!(area, 9000u64 * 6000);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let overlap =
                    a.x < b.x + b.w && a.y < b.y + b.h && b.x < a.x + a.w && b.y < a.y + a.h;
                assert!(!overlap, "тайлы пересекаются: {a:?} vs {b:?}");
            }
        }
        // Стыки без зазоров: каждый следующий тайл в строке начинается там,
        // где кончается предыдущий.
        let mut row0: Vec<&Rect> = rects.iter().filter(|r| r.y == 0).collect();
        row0.sort_by_key(|r| r.x);
        for pair in row0.windows(2) {
            assert_eq!(pair[0].x + pair[0].w, pair[1].x, "зазор/нахлёст по X");
        }
    }

    /// Гигантское изображение (экспорт из ГИС/фотошопа) на лимите 16384:
    /// 50000x30000 -> сетка 4x2, последний столбец/строка - остатки.
    #[test]
    fn tile_rects_huge_image_at_16384() {
        const MAX: u32 = 16384;
        let rects = tile_rects(50_000, 30_000, MAX).unwrap();
        assert_eq!(rects.len(), 8); // ceil(50000/16384)=4, ceil(30000/16384)=2
        assert!(rects.iter().all(|r| r.w <= MAX && r.h <= MAX));
        // Правый столбец: остаток 50000 - 3*16384 = 848.
        let right: Vec<&Rect> = rects.iter().filter(|r| r.x + r.w == 50_000).collect();
        assert_eq!(right.len(), 2, "остаточный столбец в обеих строках");
        assert!(right.iter().all(|r| r.w == 848));
        // Нижняя строка: остаток 30000 - 16384 = 13616.
        let bottom: Vec<&Rect> = rects.iter().filter(|r| r.y + r.h == 30_000).collect();
        assert_eq!(bottom.len(), 4);
        assert!(bottom.iter().all(|r| r.h == 13_616));
        let area: u64 = rects.iter().map(|r| r.w as u64 * r.h as u64).sum();
        assert_eq!(area, 50_000u64 * 30_000);
    }

    /// Изображение ровно на лимите - один тайл без нарезки (граница
    /// включительно); на пиксель больше - уже 2 тайла по одной оси.
    #[test]
    fn tile_rects_boundary_at_exact_limit() {
        assert_eq!(tile_rects(4096, 4096, 4096).unwrap().len(), 1);
        let rects = tile_rects(4097, 4096, 4096).unwrap();
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[1].w, 1, "остаток в 1 пиксель");
    }

    /// Фолбэк RGBA8: конверсия 16-бит и float в 8 бит с округлением/clamp.
    #[test]
    fn pixels_to_rgba8_downgrade() {
        let u16px = Pixels::U16(vec![0x00FF, 0x8000, 0xFFFF, u16::MAX]);
        // Стрелка >>8: 0x00FF->0, 0x8000->128, 0xFFFF->255 (включая альфу).
        assert_eq!(u16px.to_rgba8(), vec![0, 128, 255, 255]);

        let f32px = Pixels::F32(vec![-0.5, 0.25, 1.5, 1.0]);
        // clamp(0..1)*255 с округлением: -0.5->0, 0.25->64, 1.5->255, 1.0->255.
        assert_eq!(f32px.to_rgba8(), vec![0, 64, 255, 255]);
    }

    #[test]
    fn decode_png_exif_rotates_native_rgba16_before_thumbnails() {
        // 2×1 RGBA16 PNG, big-endian eXIf orientation 6. The first pixel
        // has nonzero color under zero alpha. Preserve all low bits.
        let png = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 1,
            16, 6, 0, 0, 0, 164, 178, 163, 201, 0, 0, 0, 26, 101, 88, 73, 102, 77, 77, 0, 42, 0, 0,
            0, 8, 0, 1, 1, 18, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0, 0, 214, 103, 75, 105, 0, 0,
            0, 25, 73, 68, 65, 84, 120, 156, 99, 96, 96, 100, 100, 100, 16, 100, 96, 96, 96, 98,
            100, 98, 16, 90, 125, 22, 0, 3, 109, 1, 164, 155, 116, 182, 26, 0, 0, 0, 0, 73, 69, 78,
            68, 174, 66, 96, 130,
        ];
        let image = decode_image_bytes(&png).unwrap();
        assert_eq!((image.width, image.height, image.bit_depth), (1, 2, 16));
        assert!(image.meta.alpha);
        let Pixels::U16(pixels) = image.pixels.as_ref() else {
            panic!("expected RGBA16")
        };
        assert_eq!(pixels, &[1, 257, 17, 0, 2, 258, 18, 0xabcd]);
    }

    #[test]
    fn exif_orientation_orders_asymmetric_corners() {
        for (index, expected) in [
            [1, 2, 3, 4, 5, 6],
            [3, 2, 1, 6, 5, 4],
            [6, 5, 4, 3, 2, 1],
            [4, 5, 6, 1, 2, 3],
            [1, 4, 2, 5, 3, 6],
            [4, 1, 5, 2, 6, 3],
            [6, 3, 5, 2, 4, 1],
            [3, 6, 2, 5, 1, 4],
        ]
        .into_iter()
        .enumerate()
        {
            let mut image = DecodedImage {
                width: 3,
                height: 2,
                pixels: Arc::new(Pixels::U8((1..=6).flat_map(|x| [x; 4]).collect())),
                ..Default::default()
            };
            apply_exif_orientation(&mut image, index as u16 + 1);
            assert_eq!(
                (image.width, image.height),
                if index < 4 { (3, 2) } else { (2, 3) }
            );
            assert_eq!(
                image.pixels.to_rgba8(),
                expected.map(|x| [x; 4]).as_flattened()
            );
        }
    }

    #[test]
    fn farbfeld_preserves_alpha_and_rejects_truncated_pixels() {
        let bytes = b"farbfeld\0\0\0\x01\0\0\0\x01\x12\x34\x00\x01\xff\xff\x80\x01";
        let image = decode_image_bytes(bytes).unwrap();
        let Pixels::U16(pixels) = image.pixels.as_ref() else {
            panic!("expected RGBA16")
        };
        assert_eq!(pixels, &[0x1234, 1, 65535, 0x8001]);
        assert!(decode_image_bytes(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn impossible_rasters_fail_before_pixel_allocation() {
        let short = b"qoif\0\0\0?\0\0\0\x01\x04\0\xfd\0\0\0\0\0\0\0\x01";
        for bytes in [short.as_slice(), b"P6\n128 128\n255\nabc"] {
            let Err(error) = decode_image_bytes(bytes) else {
                panic!("truncated raster accepted")
            };
            assert!(error.to_string().contains("неполные данные"), "{error}");
        }
        let mut complete = short.to_vec();
        complete.insert(15, 0xc0);
        assert_eq!(decode_image_bytes(&complete).unwrap().width, 63);
        let rgb = decode_image_bytes(b"P6\n1 1\n255\nabc").unwrap();
        assert_eq!(rgb.pixels.to_rgba8(), b"abc\xff");
    }

    #[test]
    fn oversized_header_rejected_before_decode_but_panorama_allowed() {
        use zune_core::bit_depth::BitDepth;
        // 65536×65536 RGBA8 QOI, header only.
        let oversized = b"qoif\0\x01\0\0\0\x01\0\0\x04\0";
        let Err(error) = decode_image_bytes(oversized) else {
            panic!("oversized frame accepted")
        };
        assert!(error.to_string().contains("лимит RGBA"));
        assert!(check_frame_size(0, 1, BitDepth::Eight).is_err());
        assert!(check_frame_size(usize::MAX, 2, BitDepth::Float32).is_err());
        assert!(check_frame_size(50_000, 32, BitDepth::Sixteen).is_ok());
        assert!(check_frame_size(16_384, 16_384, BitDepth::Float32).is_err());
        assert!(decode_image_bytes(b"\x89PNG\r\n\x1a\n").is_err());
    }

    #[test]
    fn decode_png_roundtrip() {
        // Генерируем PNG средствами zune-image и декодируем обратно -
        // проверка пути decode_image_file без GPU (8-бит RGBA).
        let dir = std::env::temp_dir().join("koma-test-decode");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("koma_roundtrip.png");

        let (w, h) = (7usize, 5usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                rgb.push((x * 30 % 256) as u8);
                rgb.push((y * 40 % 256) as u8);
                rgb.push(128);
            }
        }
        // Каналы планарные: раскладываем interleaved RGB по одному каналу.
        let mut channels = Vec::new();
        for c in 0..3 {
            let mut chan = zune_image::channel::Channel::from_elm(w * h, 0u8);
            let dst = chan.reinterpret_as_mut::<u8>().unwrap();
            for (i, item) in dst.iter_mut().enumerate() {
                *item = rgb[i * 3 + c];
            }
            channels.push(chan);
        }
        let img = zune_image::image::Image::new(
            channels,
            zune_core::bit_depth::BitDepth::Eight,
            w,
            h,
            zune_core::colorspace::ColorSpace::RGB,
        );
        img.save_to(&path, zune_image::codecs::ImageFormat::PNG)
            .unwrap();

        let decoded = decode_image_file(&path).unwrap();
        assert_eq!((decoded.width, decoded.height), (w as u32, h as u32));
        assert!(!decoded.hdr);
        let Pixels::U8(rgba) = decoded.pixels.as_ref() else {
            panic!("ожидался RGBA8");
        };
        assert_eq!(rgba.len(), w * h * 4);
        // Альфа дополнена непрозрачной, RGB сохранён.
        assert_eq!(rgba[0], rgb[0]);
        assert_eq!(rgba[1], rgb[1]);
        assert_eq!(rgba[2], rgb[2]);
        assert_eq!(rgba[3], 255);
        std::fs::remove_file(&path).ok();
    }

    // ----------------------- Состояние редактора -----------------------

    #[test]
    fn image_background_survives_navigation_without_affecting_cover_art() {
        let mut pass = ImagePass::new();
        pass.set_bg_mode(BgMode::Checker);
        for (path, expected) in [
            ("one.png", BgMode::Checker),
            ("cover-art", BgMode::Blur),
            ("two.png", BgMode::Checker),
        ] {
            pass.clear();
            assert_eq!(pass.display_background(), BgMode::Blur);
            pass.set_decoded(DecodedImage {
                path: path.into(),
                width: 10,
                height: 8,
                ..DecodedImage::default()
            });
            assert_eq!(pass.display_background(), expected);
            assert_eq!(pass.bg_mode(), BgMode::Checker);
        }
    }

    /// ImagePass без GPU: set_decoded/restore_edit сбрасывают состояние,
    /// undo-снапшоты восстанавливают ориентацию/кроп/цвет/вид.
    #[test]
    fn edit_state_snapshot_roundtrip() {
        let mut pass = ImagePass::new();
        let (w, h) = (10u32, 8u32);
        let img = DecodedImage {
            path: "test.png".into(),
            width: w,
            height: h,
            pixels: Arc::new(Pixels::U8(vec![64; w as usize * h as usize * 4])),
            hdr: false,
            file_size: 123,
            format: "PNG".into(),
            bit_depth: 8,
            exif: Vec::new(),
            meta: Default::default(),
            bg_thumb: None,
            hist_thumb: None,
            decode_duration: None,
            bg_thumb_duration: None,
            ..DecodedImage::default()
        };
        pass.set_decoded(img.clone());

        // Снапшот нейтрального состояния.
        let snap = pass.edit_snapshot().unwrap();
        assert!(snap.crop.is_none());

        // Меняем всё подряд.
        pass.set_crop(Some(Rect::new(2, 2, 4, 4)));
        pass.set_color(ColorAdjustment {
            brightness: 0.3,
            contrast: 1.4,
            saturation: 0.8,
            gamma: 1.2,
            ..Default::default()
        });
        pass.set_fit_mode(FitMode::Percent);

        // Откат: снапшот вернул всё.
        pass.restore_edit(snap);
        assert_eq!(pass.crop(), None);
        assert!(pass.color().is_neutral());
        assert_eq!(pass.fit_mode(), FitMode::Fit);
        assert_eq!((pass.display_dims().0, pass.display_dims().1), (10, 8));
    }

    #[test]
    fn straightened_crop_keeps_the_same_source_point_under_zoom() {
        let mut pass = ImagePass::new();
        pass.set_decoded(DecodedImage {
            width: 300,
            height: 250,
            ..DecodedImage::default()
        });
        pass.set_crop(Some(Rect::new(20, 30, 200, 200)));
        pass.set_straighten(45.0, true);
        for side in [100.0, 400.0] {
            pass.last_viewport = Some((side, side));
            assert!((pass.auto_crop_zoom() - 2.0_f32.sqrt()).abs() < 1e-5);
        }
        // A point 30 source pixels to the right rotates down and right.
        pass.pan_by(4.0, -6.0);
        let cursor = (264.0, 254.0);
        for factor in [1.0, 2.0] {
            pass.zoom_at(factor, cursor.0, cursor.1);
            let (x, y) = pass.window_to_image(cursor.0, cursor.1).unwrap();
            assert!((x - 150.0).abs() < 1e-4 && (y - 130.0).abs() < 1e-4);
        }
    }

    #[test]
    fn display_dims_crop_aware() {
        let mut pass = ImagePass::new();
        let (w, h) = (10u32, 8u32);
        pass.set_decoded(DecodedImage {
            path: "test.png".into(),
            width: w,
            height: h,
            pixels: Arc::new(Pixels::U8(vec![0; w as usize * h as usize * 4])),
            hdr: false,
            file_size: 0,
            format: String::new(),
            bit_depth: 8,
            exif: Vec::new(),
            meta: Default::default(),
            bg_thumb: None,
            hist_thumb: None,
            decode_duration: None,
            bg_thumb_duration: None,
            ..DecodedImage::default()
        });
        // Кроп отсекает отображаемую область в углу буфера.
        pass.set_crop(Some(Rect::new(1, 2, 4, 4)));
        assert_eq!(pass.display_dims(), (4, 4));
        pass.set_crop(None);
        assert_eq!(pass.display_dims(), (10, 8));
    }

    #[test]
    fn before_after_with_released_cpu_pixels() {
        let mut pass = ImagePass::new();
        let (w, h) = (10u32, 8u32);
        let orig = DecodedImage {
            path: "test.png".into(),
            width: w,
            height: h,
            pixels: Arc::new(Pixels::U8(vec![0; w as usize * h as usize * 4])),
            hdr: false,
            file_size: 0,
            format: String::new(),
            bit_depth: 8,
            exif: Vec::new(),
            meta: Default::default(),
            bg_thumb: None,
            hist_thumb: None,
            decode_duration: None,
            bg_thumb_duration: None,
            ..DecodedImage::default()
        };
        pass.set_decoded(orig);
        let snap_orig = pass.edit_snapshot().unwrap();
        // Применяем кроп и цветокоррекцию:
        pass.set_crop(Some(Rect::new(1, 1, 6, 6)));
        let col = ColorAdjustment {
            brightness: 0.2,
            ..Default::default()
        };
        pass.set_color(col);

        let snap_edited = pass.edit_snapshot().unwrap();
        assert!(snap_edited.img.same_pixels(&snap_orig.img));
        assert_eq!(snap_edited.img.pixels.pixel_count(), 80);
        // Включение До/После (восстановление оригинала):
        pass.restore_edit(snap_orig);
        assert_eq!(pass.crop, None);
        assert_eq!(pass.color, ColorAdjustment::default());

        // Выключение До/После (возврат правок):
        pass.restore_edit(snap_edited);
        assert_eq!(pass.crop, Some(Rect::new(1, 1, 6, 6)));
        assert_eq!(pass.color.brightness, 0.2);
    }

    #[test]
    fn preview_is_not_an_editable_revision() {
        let mut pass = ImagePass::new();
        pass.set_decoded(DecodedImage::preview_from_thumb(
            "thumb.png",
            1,
            1,
            Arc::new(Pixels::U8(vec![0; 4])),
        ));
        assert!(pass.edit_snapshot().is_none());
    }

    #[test]
    fn restore_same_size_baked_revision() {
        let mut pass = ImagePass::new();
        let image = |value| DecodedImage {
            width: 2,
            height: 1,
            baked: true,
            pixels: Arc::new(Pixels::U16(vec![value; 8])),
            ..Default::default()
        };
        pass.set_edited(image(100));
        let first = pass.edit_snapshot().unwrap();
        pass.set_edited(image(200));
        assert!(!first.img.same_pixels(pass.active_image().unwrap()));
        pass.restore_edit(first.clone());
        assert!(first.img.same_pixels(pass.active_image().unwrap()));
        pass.upgrade_to_full(image(300));
        assert!(first.img.same_pixels(pass.active_image().unwrap()));
    }

    #[test]
    fn tiles_count_grid_matches_tile_rects() {
        let mut pass = ImagePass::new();
        pass.set_max_tex_size(64);
        assert_eq!(pass.tiles_count_grid(100, 70), 4);
        assert_eq!(pass.tiles_count_grid(64, 64), 1);
    }

    /// Генерация диагностических паттернов для визуальной проверки GPU-
    /// трансформаций (запуск приложения с KOMA_DUMP): маркеры по углам,
    /// градиент и крестики в центрах четвертей - позволяют по выгрузке кадра
    /// однозначно судить о повороте/отражении/кропе.
    #[test]
    fn generate_diag_patterns() {
        let pattern = |w: u32, h: u32| -> Vec<u8> {
            let mut v = Vec::with_capacity(w as usize * h as usize * 4);
            for y in 0..h {
                for x in 0..w {
                    // Фон - градиент по X (заметен флип и поворот).
                    let mut r = (x * 8 + 20).min(255) as u8;
                    let mut g = 30u8;
                    let mut b = 90u8;
                    // Угловые маркеры 4×4: TL красный, TR зелёный,
                    // BL синий, BR жёлтый.
                    let marker = if x < 4 && y < 4 {
                        Some((255u8, 20u8, 20u8))
                    } else if x + 4 >= w && y < 4 {
                        Some((20, 255, 20))
                    } else if x < 4 && y + 4 >= h {
                        Some((20, 20, 255))
                    } else if x + 4 >= w && y + 4 >= h {
                        Some((255, 255, 20))
                    } else {
                        None
                    };
                    if let Some((mr, mg, mb)) = marker {
                        (r, g, b) = (mr, mg, mb);
                    }
                    // Белые крестики в центрах четвертей.
                    let (qx, qy) = (w / 4, h / 4);
                    for (px, py) in [(qx, qy), (3 * qx, qy), (qx, 3 * qy), (3 * qx, 3 * qy)] {
                        let near_x = (x as i32 - px as i32).abs() <= 1;
                        let near_y = (y as i32 - py as i32).abs() <= 1;
                        if (near_x && near_y)
                            || ((x as i32 - px as i32).abs() <= 1 && near_y)
                            || ((y as i32 - py as i32).abs() <= 1 && near_x)
                        {
                            (r, g, b) = (240, 240, 240);
                        }
                    }
                    v.extend_from_slice(&[r, g, b, 255]);
                }
            }
            v
        };
        let dir = std::env::temp_dir().join("koma-orient");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, (w, h)) in [("small.png", (16u32, 12u32)), ("big.png", (96u32, 72u32))] {
            let img = zune_image::image::Image::from_u8(
                &pattern(w, h),
                w as usize,
                h as usize,
                zune_core::colorspace::ColorSpace::RGBA,
            );
            let path = dir.join(name);
            img.save_to(&path, zune_image::codecs::ImageFormat::PNG)
                .unwrap();
        }
    }

    #[test]
    fn proxy_scaled_down_and_preview_thumb() {
        let (orig_w, orig_h) = (7000u32, 3000u32);
        let orig = DecodedImage {
            path: "test_7k.jpg".into(),
            width: orig_w,
            height: orig_h,
            pixels: Arc::new(Pixels::U8(vec![128; orig_w as usize * orig_h as usize * 4])),
            ..DecodedImage::default()
        };
        let proxy = make_proxy_image(orig);
        assert!(proxy.is_proxy);
        assert_eq!(proxy.width, 7000);
        assert_eq!(proxy.height, 3000);
        assert_eq!(proxy.proxy_width, 2560);
        assert_eq!(proxy.proxy_height, 1097);
        assert_eq!(proxy.pixels.pixel_count(), 2560 * 1097);

        // Preview from thumbnail
        let thumb_pixels = Arc::new(Pixels::U8(vec![200; 160 * 90 * 4]));
        let preview = DecodedImage::preview_from_thumb("test_7k.jpg", 160, 90, thumb_pixels);
        assert!(preview.is_proxy);
        assert_eq!(preview.proxy_width, 160);
        assert_eq!(preview.proxy_height, 90);
        assert_eq!(preview.pixels.pixel_count(), 160 * 90);
    }
}
