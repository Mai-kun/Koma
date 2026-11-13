//! Пасс изображений: декодированные `zune-image` кадры загружаются напрямую
//! в libplacebo/OpenGL (без инициализации FFmpeg — AGENT.md, инвариант 2).
//!
//! Декодирование выполняется в рабочем потоке (AGENT.md, инвариант 3),
//! сюда приходит уже готовый interleaved кадр — `set_decoded` из UI-потока,
//! загрузка в `pl_tex` и `pl_render_image` — из `BeforeRendering`.
//!
//! Поддержка больших изображений: если размер превышает лимит текстуры
//! (`GL_MAX_TEXTURE_SIZE` / `pl_gpu_limits.max_tex_2d_dim`), кадр нарезается
//! на сетку тайлов и рендерится по кускам (по одному `pl_render_image` на
//! тайл с обрезкой по видимой области).

use core::ffi::{c_int, c_uint, c_void};
use std::path::Path;

use glow::HasContext;

use super::context::{CLEAR_COLOR, PlaceboContext};
use super::gl_state::GlStateGuard;
use super::placebo;

/// `GL_RGBA8` — внутренний формат target-обёртки (см. `pl_opengl_wrap_params`).
const GL_RGBA8: c_int = 0x8058;

/// Границы зума относительно aspect-fit: от 1/50 до 64x.
const MIN_ZOOM: f32 = 0.02;
const MAX_ZOOM: f32 = 64.0;

/// Пиксели готового к загрузке в GPU изображения (строки сверху вниз).
pub enum Pixels {
    /// RGBA8 — стандартный путь.
    U8(Vec<u8>),
    /// RGBA16 (JPEG-XL 16-bit, PNG 16-bit).
    U16(Vec<u16>),
    /// RGBA32F — линейный свет (HDR: Radiance `.hdr`, EXR).
    F32(Vec<f32>),
}

impl Pixels {
    pub fn bytes_per_pixel(&self) -> usize {
        match self {
            Pixels::U8(_) => 4,
            Pixels::U16(_) => 8,
            Pixels::F32(_) => 16,
        }
    }

    /// Число пикселей в буфере (width * height).
    fn pixel_count(&self) -> usize {
        match self {
            Pixels::U8(v) => v.len() / 4,
            Pixels::U16(v) => v.len() / 4,
            Pixels::F32(v) => v.len() / 4,
        }
    }

    fn as_ptr(&self) -> *const c_void {
        match self {
            Pixels::U8(v) => v.as_ptr() as *const c_void,
            Pixels::U16(v) => v.as_ptr() as *const c_void,
            Pixels::F32(v) => v.as_ptr() as *const c_void,
        }
    }

    /// Даунгрейд в RGBA8 — фолбэк для GPU без фильтруемых 16/32-бит форматов.
    fn to_rgba8(&self) -> Vec<u8> {
        match self {
            Pixels::U8(v) => v.clone(),
            Pixels::U16(v) => v.iter().map(|&x| (x >> 8) as u8).collect(),
            Pixels::F32(v) => v
                .iter()
                .map(|&x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
                .collect(),
        }
    }
}

/// Готовое к загрузке в GPU изображение.
pub struct DecodedImage {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    /// Линейный свет (HDR-источник) — влияет на выбор color transfer.
    pub hdr: bool,
}

/// Zero-инициализация POD-структур bindgen; обязательные поля заполняются явно.
unsafe fn zeroed<T>() -> T {
    // SAFETY: POD-структуры C ABI из биндингов libplacebo.
    unsafe { core::mem::zeroed() }
}

/// Аналог инлайн-хелпера `pl_color_space_srgb` (bindgen inline-функции
/// заголовков не генерирует). Для HDR — линейный transfer.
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

/// Интерливинг планарных каналов zune в packed RGBA (`fill` — альфа при её
/// отсутствии, обычно «непрозрачно»: 255 / 65535 / 1.0).
fn interleave_rgba<T: Copy>(planes: &[Vec<T>], fill: T) -> Vec<T> {
    let n = planes.len().min(4);
    let count = planes[0].len();
    let mut out = Vec::with_capacity(count * 4);
    for px in 0..count {
        for plane in &planes[..n] {
            out.push(plane[px]);
        }
        out.extend(core::iter::repeat_n(fill, 4 - n));
    }
    out
}

/// Декод файла в packed RGBA с сохранением родной разрядности:
/// 8 бит -> RGBA8, 16 бит -> RGBA16, float (HDR) -> RGBA32F.
/// Вызывается ТОЛЬКО из рабочего потока (инвариант №3: UI/рендер-поток
/// не читает диск и не декодирует).
pub fn decode_image_file(path: &Path) -> anyhow::Result<DecodedImage> {
    let options = decode_options();
    let img = zune_image::image::Image::open_with_options(path, options)?;
    image_to_decoded(img, &path.display().to_string())
}

/// Декод изображения из памяти (обложка аудиофайла из метаданных).
/// Вызывается ТОЛЬКО из рабочего потока.
pub fn decode_image_bytes(bytes: &[u8]) -> anyhow::Result<DecodedImage> {
    let options = decode_options();
    let img = zune_image::image::Image::read(zune_core::bytestream::ZCursor::new(bytes), options)?;
    image_to_decoded(img, "cover-art")
}

/// Общие опции декодера: снимаем дефолтные ограничения zune-png (16384 px) —
/// большие изображения легитимны, их нарезает на тайлы сам рендерер.
fn decode_options() -> zune_core::options::DecoderOptions {
    zune_core::options::DecoderOptions::default()
        .set_max_width(1 << 24)
        .set_max_height(1 << 24)
}

/// Конверсия декодированного `zune-image` кадра в packed RGBA для GPU.
fn image_to_decoded(mut img: zune_image::image::Image, label: &str) -> anyhow::Result<DecodedImage> {
    let src_colorspace = img.colorspace();
    let src_depth = img.depth();
    let hdr = src_depth == zune_core::bit_depth::BitDepth::Float32;

    // Конвертация цветового пространства в RGBA; если конвертер не умеет
    // работать с родной разрядностью — падаем на 8 бит.
    img.convert_color(zune_core::colorspace::ColorSpace::RGBA).or_else(|conv_err| {
        if src_depth == zune_core::bit_depth::BitDepth::Eight {
            Err(conv_err)
        } else {
            tracing::warn!(
                target: "render",
                path = label,
                error = %conv_err,
                "конвертация цветов безуспешна в родной разрядности — понижаю до 8 бит"
            );
            img.convert_depth(zune_core::bit_depth::BitDepth::Eight)?;
            img.convert_color(zune_core::colorspace::ColorSpace::RGBA)
        }
    })?;

    let (width, height) = img.metadata().dimensions();
    anyhow::ensure!(
        width > 0 && height > 0,
        "{label}: нулевые размеры декодированного изображения"
    );
    let (width, height) = (width as u32, height as u32);

    // zune хранит каналы планарно — интерливим в packed RGBA.
    let out_depth = img.depth();
    let pixels = match out_depth {
        zune_core::bit_depth::BitDepth::Float32 => {
            let planes = planes_as::<f32>(&img, label)?;
            Pixels::F32(interleave_rgba(&planes, 1.0))
        }
        zune_core::bit_depth::BitDepth::Sixteen => {
            let planes = planes_as::<u16>(&img, label)?;
            Pixels::U16(interleave_rgba(&planes, u16::MAX))
        }
        _ => {
            let planes = planes_as::<u8>(&img, label)?;
            Pixels::U8(interleave_rgba(&planes, 255u8))
        }
    };

    tracing::info!(
        target: "render",
        path = label,
        width,
        height,
        src_colorspace = ?src_colorspace,
        src_depth = ?src_depth,
        out_format = ?out_depth,
        hdr,
        "изображение декодировано (zune-image)"
    );

    Ok(DecodedImage {
        path: label.to_string(),
        width,
        height,
        pixels,
        hdr,
    })
}

/// Планарные каналы изображения как срезы `T` (разрядность уже согласована).
fn planes_as<T: Copy + Default + 'static>(
    img: &zune_image::image::Image,
    label: &str,
) -> anyhow::Result<Vec<Vec<T>>> {
    img.channels_ref(false)
        .iter()
        .map(|c| {
            c.reinterpret_as::<T>()
                .map(<[T]>::to_vec)
                .map_err(|e| anyhow::anyhow!("{label}: {e:?}"))
        })
        .collect()
}

/// Прямоугольник изображения в пикселях (для тайлов).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Нарезка изображения размера `width x height` на сетку тайлов со стороной
/// не более `max` (последний тайл строки/столбца — остаток). Чистая функция,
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

/// Активное изображение: принято в UI-потоке, рендерится каждый кадр.
struct ActiveImage {
    path: String,
    width: u32,
    height: u32,
    pixels: Pixels,
    hdr: bool,
}

/// Вид: зум относительно aspect-fit и смещение центра изображения от центра
/// окна (физические пиксели). Пересчитывается в прямоугольник на каждом кадре.
#[derive(Debug, Clone, Copy)]
struct View {
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
}

impl Default for View {
    fn default() -> Self {
        Self { zoom: 1.0, pan_x: 0.0, pan_y: 0.0 }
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
    /// Прямоугольник изображения в окне: (dx, dy) — верхний левый угол,
    /// `scale` — текущий масштаб.
    fn dest_rect(
        &self,
        img_w: u32,
        img_h: u32,
        win_w: f32,
        win_h: f32,
    ) -> (f32, f32, f32) {
        let fit = fit_scale(img_w, img_h, win_w, win_h);
        let scale = fit * self.zoom;
        let dw = img_w as f32 * scale;
        let dh = img_h as f32 * scale;
        let dx = (win_w - dw) / 2.0 + self.pan_x;
        let dy = (win_h - dh) / 2.0 + self.pan_y;
        (dx, dy, scale)
    }
}

pub struct ImagePass {
    /// Декодировано рабочим потоком, ждёт следующего `BeforeRendering`.
    pending: Option<DecodedImage>,
    /// Изображение, которое рендерится прямо сейчас.
    active: Option<ActiveImage>,
    /// Тайлы активного изображения (один элемент, если лимит не превышен).
    tiles: Vec<Tile>,
    /// Ключ кэша загруженных тайлов: путь + размеры + байт на пиксель.
    uploaded_key: Option<(String, u32, u32, u32)>,
    /// pl_gpu, сохранённый при первой загрузке — для уничтожения в Drop.
    gpu: Option<placebo::pl_gpu>,
    /// `GL_MAX_TEXTURE_SIZE`, запрошенный в RenderingSetup (0 = неизвестен).
    max_tex_size: u32,
    /// Текущий вид (зум/панорамирование).
    view: View,
    /// Физический размер окна с прошлого кадра — для зума к курсору до рендера.
    last_viewport: Option<(f32, f32)>,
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
        }
    }

    /// Лимит текстуры из `GL_MAX_TEXTURE_SIZE` (запрашивается в setup).
    pub fn set_max_tex_size(&mut self, size: u32) {
        self.max_tex_size = size;
    }

    /// Новый декодированный кадр (вызывается из UI-потока). Вид сбрасывается
    /// на aspect-fit по центру.
    pub fn set_decoded(&mut self, img: DecodedImage) {
        tracing::info!(
            target: "render",
            path = %img.path,
            width = img.width,
            height = img.height,
            bytes = img.pixels.bytes_per_pixel() * img.pixels.pixel_count(),
            "ImagePass: получено декодированное изображение"
        );
        self.pending = Some(img);
        self.view = View::default();
    }

    /// Есть ли изображение для рендера (для UI: курсор, HUD).
    pub fn has_image(&self) -> bool {
        self.pending.is_some() || self.active.is_some()
    }

    /// Очистить пасс (например, при переключении с обложки на трек без
    /// обложки): рендерится только фоновая заливка.
    pub fn clear(&mut self) {
        self.pending = None;
        self.active = None;
        self.view = View::default();
        self.destroy_tex();
    }

    /// Плавный зум колесом мыши: `factor` — множитель масштаба,
    /// (`cx`, `cy`) — курсор в физических пикселях окна (точка зума).
    pub fn zoom_at(&mut self, factor: f32, cx: f32, cy: f32) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let new_zoom = (self.view.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let (win_w, win_h) = match self.last_viewport {
            Some((w, h)) if w > 0.0 && h > 0.0 => (w, h),
            // Окно ещё не рендерилось — меняем только зум, пан останется 0.
            _ => {
                self.view.zoom = new_zoom;
                return;
            }
        };
        let (dx, dy, scale) = self.view.dest_rect(active.width, active.height, win_w, win_h);
        // Пиксель изображения под курсором — остаётся под курсором после зума.
        let ix = (cx - dx) / scale;
        let iy = (cy - dy) / scale;
        let new_scale = fit_scale(active.width, active.height, win_w, win_h) * new_zoom;
        let dx2 = cx - ix * new_scale;
        let dy2 = cy - iy * new_scale;
        self.view = View {
            zoom: new_zoom,
            pan_x: dx2 + active.width as f32 * new_scale / 2.0 - win_w / 2.0,
            pan_y: dy2 + active.height as f32 * new_scale / 2.0 - win_h / 2.0,
        };
    }

    /// Панорамирование перетаскиванием (`dx`, `dy` — физические пиксели).
    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        if self.has_image() {
            self.view.pan_x += dx;
            self.view.pan_y += dy;
        }
    }

    /// Сброс вида: aspect-fit по центру (двойной клик).
    pub fn reset_view(&mut self) {
        self.view = View::default();
    }

    /// Освободить все текстуры изображения (teardown / пересоздание).
    pub fn destroy_tex(&mut self) {
        for tile in self.tiles.drain(..) {
            let mut tex = tile.tex;
            if let Some(gpu) = self.gpu {
                // SAFETY: `tex` — единственная обёртка pl_tex для этой текстуры.
                unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
            }
        }
        self.uploaded_key = None;
    }

    /// Рендер текущего изображения через libplacebo. Возвращает `true`,
    /// если кадр был отрисован; `false` — пустое состояние (фон уже залит).
    ///
    /// Вызывается только из `RenderingState::BeforeRendering` (GL current).
    pub fn render(&mut self, ctx: &PlaceboContext, gl: &glow::Context) -> anyhow::Result<bool> {
        let gpu = ctx.gpu;

        // Кадр-страж: сохранить состояние FemtoVG, выключить scissor/blend;
        // на выходе — восстановить всё обратно.
        let guard = GlStateGuard::new(gl);

        let viewport = guard.viewport();
        let fbo = guard.current_fbo();
        let (vp_w, vp_h) = (viewport[2], viewport[3]);

        if self.gpu.is_none() {
            self.gpu = Some(gpu);
        }

        // Базовая заливка: непрозрачный тёмный фон. На Wayland без неё окно
        // становится «стеклом» (FemtoVG очистил backbuffer прозрачным).
        unsafe {
            gl.clear_color(CLEAR_COLOR[0], CLEAR_COLOR[1], CLEAR_COLOR[2], CLEAR_COLOR[3]);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }

        // Смена изображения: pending -> active, текстуры пересоздаются.
        if let Some(img) = self.pending.take() {
            self.destroy_tex();
            self.active = Some(ActiveImage {
                path: img.path,
                width: img.width,
                height: img.height,
                pixels: img.pixels,
                hdr: img.hdr,
            });
            self.uploaded_key = None;
        }
        if self.active.is_none() {
            tracing::debug!(
                target: "render",
                fbo,
                viewport_w = vp_w,
                viewport_h = vp_h,
                "BeforeRendering: пустое состояние — фон залит"
            );
            return Ok(false);
        }

        // Физический размер фреймбуфера == GL_VIEWPORT (FemtoVG выставляет
        // его в физических пикселях поверхности); scale_factor уже учтён.
        if vp_w <= 0 || vp_h <= 0 {
            anyhow::bail!("GL_VIEWPORT нулевой ({vp_w}x{vp_h}), кадр пропущен");
        }
        let (win_w, win_h) = (vp_w as f32, vp_h as f32);
        self.last_viewport = Some((win_w, win_h));

        self.ensure_uploaded(gpu)?;

        let (img_w, img_h, hdr) = {
            let a = self.active.as_ref().expect("проверено выше");
            (a.width, a.height, a.hdr)
        };

        // Обёртка текущего framebuffer (texture=0 => FBO-only wrap; формат
        // libplacebo инферирует из attachment, iformat задан для полноты).
        let mut target_tex: placebo::pl_tex = unsafe {
            placebo::pl_opengl_wrap(
                gpu,
                &placebo::pl_opengl_wrap_params {
                    texture: 0,
                    framebuffer: fbo.max(0) as c_uint,
                    width: vp_w,
                    height: vp_h,
                    depth: 0,
                    target: 0,
                    iformat: GL_RGBA8,
                },
            )
        };
        anyhow::ensure!(
            !target_tex.is_null(),
            "pl_opengl_wrap(fbo={fbo}, {vp_w}x{vp_h}) вернул NULL"
        );

        let (dx, dy, scale) = self.view.dest_rect(img_w, img_h, win_w, win_h);

        let params = placebo::pl_render_params {
            background: placebo::pl_clear_mode_PL_CLEAR_COLOR,
            border: placebo::pl_clear_mode_PL_CLEAR_COLOR,
            background_color: [CLEAR_COLOR[0], CLEAR_COLOR[1], CLEAR_COLOR[2]],
            background_transparency: 0.0, // непрозрачный letterbox
            ..unsafe { zeroed() }
        };

        let mut rendered = 0usize;
        for tile in &self.tiles {
            // Прямоугольник тайла в окне (физ. пиксели, y вниз).
            let x0 = dx + tile.rect.x as f32 * scale;
            let y0 = dy + tile.rect.y as f32 * scale;
            let x1 = x0 + tile.rect.w as f32 * scale;
            let y1 = y0 + tile.rect.h as f32 * scale;
            // Обрезка по видимой области окна.
            let tx0 = x0.max(0.0);
            let ty0 = y0.max(0.0);
            let tx1 = x1.min(win_w);
            let ty1 = y1.min(win_h);
            if tx1 - tx0 < 0.5 || ty1 - ty0 < 0.5 {
                continue; // тайл целиком вне окна
            }

            let image = placebo::pl_frame {
                num_planes: 1,
                planes: [
                    placebo::pl_plane {
                        texture: tile.tex,
                        flipped: false, // данные загружены строками сверху вниз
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
                crop: placebo::pl_rect2df {
                    x0: tile.rect.x as f32,
                    y0: tile.rect.y as f32,
                    x1: (tile.rect.x + tile.rect.w) as f32,
                    y1: (tile.rect.y + tile.rect.h) as f32,
                },
                rotation: placebo::PL_ROTATION_0 as i32,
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
                crop: placebo::pl_rect2df {
                    x0: tx0,
                    y0: ty0,
                    x1: tx1,
                    y1: ty1,
                },
                rotation: placebo::PL_ROTATION_0 as i32,
                ..unsafe { zeroed() }
            };

            // Проверяем возвращаемый bool! Подробности ошибки libplacebo
            // напишет сам — C-коллбэк pl_log_params прокидывает их в tracing.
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
        // окна меняет FBO/размеры — на следующем кадре обёртка пересоздаётся).
        unsafe { placebo::pl_tex_destroy(gpu, &mut target_tex) };

        if rendered == 0 && !self.tiles.is_empty() {
            anyhow::bail!("ни один тайл не отрисован (см. лог libplacebo выше)");
        }

        drop(guard);
        Ok(rendered > 0)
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
    /// Одно изображение <= лимита — одна текстура; больше — сетка тайлов.
    fn ensure_uploaded(&mut self, gpu: placebo::pl_gpu) -> anyhow::Result<()> {
        // Ключ кэша: путь + размеры + байт/пиксель (может измениться при
        // фолбэке в RGBA8 — ключ пересчитывается в конце).
        let key = {
            let a = self
                .active
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("ensure_uploaded без активного изображения"))?;
            (a.path.clone(), a.width, a.height, a.pixels.bytes_per_pixel() as u32)
        };
        if self.uploaded_key.as_ref() == Some(&key) && !self.tiles.is_empty() {
            return Ok(());
        }

        let max_tex = self.effective_max_tex(gpu).max(1);
        let rects = tile_rects(key.1, key.2, max_tex)?;

        // Загрузка с одним возможным ретраем: GPU без фильтруемых 16/32-бит
        // форматов получает весь кадр, даунгрейженный в RGBA8.
        'upload: loop {
            self.destroy_tex();
            let native = !matches!(
                self.active.as_ref().expect("проверено выше").pixels,
                Pixels::U8(_)
            );

            for rect in &rects {
                // Заимствование active — только внутри блока: результат
                // пушится в self.tiles после его завершения.
                let uploaded = {
                    let a = self.active.as_ref().expect("проверено выше");
                    Self::upload_tile(gpu, a.width, &a.pixels, rect)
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
                            "загрузка в родной разрядности не удалась — фолбэк в RGBA8"
                        );
                        let fallback =
                            self.active.as_ref().expect("проверено выше").pixels.to_rgba8();
                        if let Some(a) = self.active.as_mut() {
                            a.pixels = Pixels::U8(fallback);
                        }
                        continue 'upload;
                    }
                }
            }
            break;
        }

        let key = {
            let a = self.active.as_ref().expect("проверено выше");
            (a.path.clone(), a.width, a.height, a.pixels.bytes_per_pixel() as u32)
        };
        self.uploaded_key = Some(key);
        Ok(())
    }

    /// Загрузка одного тайла (или всего кадра, если rect покрывает его целиком)
    /// в `pl_tex` через `pl_upload_plane`. Строка данных — полная ширина кадра,
    /// поэтому `row_stride` не совпадает с шириной тайла (pitch > width).
    fn upload_tile(
        gpu: placebo::pl_gpu,
        image_width: u32,
        pixels: &Pixels,
        rect: &Rect,
    ) -> anyhow::Result<placebo::pl_tex> {
        let bpp = pixels.bytes_per_pixel();
        let row_stride = image_width as usize * bpp;
        let offset = (image_width as usize * rect.y as usize + rect.x as usize) * bpp;
        // SAFETY: offset + (rect.h-1) * row_stride + rect.w * bpp не выходит
        // за пределы буфера пикселей (rect внутри кадра по построению).
        let data_ptr = unsafe { (pixels.as_ptr() as *const u8).add(offset) as *const c_void };

        let (type_, component_size): (placebo::pl_fmt_type, [c_int; 4]) = match pixels {
            Pixels::U8(_) => (placebo::pl_fmt_type_PL_FMT_UNORM, [8, 8, 8, 8]),
            Pixels::U16(_) => (placebo::pl_fmt_type_PL_FMT_UNORM, [16, 16, 16, 16]),
            Pixels::F32(_) => (placebo::pl_fmt_type_PL_FMT_FLOAT, [32, 32, 32, 32]),
        };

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

        let mut tex: placebo::pl_tex = core::ptr::null_mut();
        let mut plane = unsafe { zeroed::<placebo::pl_plane>() };
        // pl_upload_plane: находит pl_fmt (rgba8/rgba16/rgba32f), создаёт
        // pl_tex (sampleable + host_writable) и выполняет загрузку.
        let ok = unsafe { placebo::pl_upload_plane(gpu, &mut plane, &mut tex, &data) };
        anyhow::ensure!(
            ok && !tex.is_null() && !plane.texture.is_null(),
            "pl_upload_plane {rect:?} не удался (см. лог libplacebo)"
        );

        // pl_render_image масштабирует тайлы фильтром — формат обязан уметь
        // линейную фильтрацию; иначе (например rgba32f без float-linear)
        // рендер упадёт. Проверяем caps и сигнализируем фолбэк.
        // SAFETY: чтение параметров валидного pl_tex/pl_fmt.
        let fmt = unsafe { (*tex).params.format };
        anyhow::ensure!(!fmt.is_null(), "pl_upload_plane: tex без формата");
        let caps = unsafe { (*fmt).caps };
        anyhow::ensure!(
            caps & placebo::pl_fmt_caps_PL_FMT_CAP_LINEAR != 0,
            "формат тайла {rect:?} не поддерживает линейную фильтрацию"
        );

        Ok(tex)
    }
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
    fn tile_rects_small_image_single_tile() {
        let rects = tile_rects(100, 80, 4096).unwrap();
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0], Rect { x: 0, y: 0, w: 100, h: 80 });
    }

    #[test]
    fn tile_rects_grid_covers_everything() {
        // 100x70 при лимите 64 -> сетка 2x2 с остаточными тайлами.
        let rects = tile_rects(100, 70, 64).unwrap();
        assert_eq!(rects.len(), 4);
        assert!(rects.contains(&Rect { x: 0, y: 0, w: 64, h: 64 }));
        assert!(rects.contains(&Rect { x: 64, y: 0, w: 36, h: 64 }));
        assert!(rects.contains(&Rect { x: 0, y: 64, w: 64, h: 6 }));
        assert!(rects.contains(&Rect { x: 64, y: 64, w: 36, h: 6 }));

        // Площадь тайлов равна площади изображения, пересечений нет.
        let area: u64 = rects.iter().map(|r| r.w as u64 * r.h as u64).sum();
        assert_eq!(area, 100 * 70);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let overlap_x = a.x < b.x + b.w && b.x < a.x + a.w;
                let overlap_y = a.y < b.y + b.h && b.y < a.y + a.h;
                assert!(!(overlap_x && overlap_y), "тайлы пересекаются: {a:?} vs {b:?}");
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
                let overlap = a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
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
    /// 50000x30000 -> сетка 4x2, последний столбец/строка — остатки.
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

    /// Изображение ровно на лимите — один тайл без нарезки (граница
    /// включительно); на пиксель больше — уже 2 тайла по одной оси.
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
    fn decode_png_roundtrip() {
        // Генерируем PNG средствами zune-image и декодируем обратно —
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
        img.save_to(&path, zune_image::codecs::ImageFormat::PNG).unwrap();

        let decoded = decode_image_file(&path).unwrap();
        assert_eq!((decoded.width, decoded.height), (w as u32, h as u32));
        assert!(!decoded.hdr);
        let Pixels::U8(rgba) = &decoded.pixels else {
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
}
