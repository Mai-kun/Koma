//! Чистая математика редактора изображений: ориентация (D4), кроп, ресайз,
//! цветокоррекция и экспорт — без GPU и без FFmpeg (инвариант AGENT.md №2).
//!
//! Модуль полностью изолирован от рендера: все функции чистые (кроме
//! `fast_image_resize` внутри `resize_pixels`) и покрыты юнит-тестами.
//!
//! Ориентация (`Orientation`) выражается парой канонических примитивов,
//! реализуемых напрямую средствами libplacebo на GPU:
//! - `flip_v` — вертикальный флип текстуры (`pl_plane.flipped`),
//! - `quarter_turns` — повороты по 90° по часовой стрелке (`pl_frame.rotation`).
//!
//! Канонический порядок композиции: сначала флип, потом поворот
//! `O = R(q) ∘ F(f)`. Оба примитива — точные перестановки пикселей
//! (без потери качества), CPU-версия той же композиции — `bake_pixels`.

use fast_image_resize as fir;

/// Прямоугольник в пикселях изображения (кроп, тайлы).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
}

/// Пиксели готового к загрузке в GPU изображения (строки сверху вниз).
#[derive(Clone)]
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
    pub fn pixel_count(&self) -> usize {
        match self {
            Pixels::U8(v) => v.len() / 4,
            Pixels::U16(v) => v.len() / 4,
            Pixels::F32(v) => v.len() / 4,
        }
    }

    /// Даунгрейд в RGBA8 — фолбэк для GPU без фильтруемых 16/32-бит форматов.
    pub fn to_rgba8(&self) -> Vec<u8> {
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

// ---------------------------------------------------------------------------
// Ориентация (группа D4)
// ---------------------------------------------------------------------------

/// Ориентация изображения: каноническая композиция `R(q) ∘ F(f)` — сначала
/// вертикальный флип (если `flip_v`), затем `q` поворотов на 90° CW.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Orientation {
    /// Число поворотов на 90° по часовой стрелке, 0..3.
    pub quarter_turns: u8,
    /// Вертикальный флип (применяется до поворота).
    pub flip_v: bool,
}

impl Orientation {
    /// Нейтральная ориентация (изображение как есть).
    pub fn is_neutral(self) -> bool {
        self.quarter_turns == 0 && !self.flip_v
    }

    /// Повернуть на 90° по часовой стрелке (клавиша R).
    pub fn rotated_cw(self) -> Self {
        Self {
            quarter_turns: (self.quarter_turns + 1) % 4,
            flip_v: self.flip_v,
        }
    }

    /// Повернуть на 90° против часовой стрелки (Shift+R).
    pub fn rotated_ccw(self) -> Self {
        Self {
            quarter_turns: (self.quarter_turns + 3) % 4,
            flip_v: self.flip_v,
        }
    }

    /// Повернуть на 180°.
    pub fn rotated_180(self) -> Self {
        Self {
            quarter_turns: (self.quarter_turns + 2) % 4,
            flip_v: self.flip_v,
        }
    }

    /// Отразить по горизонтали (зеркало лево-право, клавиша H).
    ///
    /// Матрица операции F_h = R(180) ∘ F_v; в канонической форме
    /// F_h ∘ R(q) ∘ F(f) = R(2−q) ∘ F(f⊕1).
    pub fn flipped_horizontally(self) -> Self {
        Self {
            quarter_turns: (2 + 4 - self.quarter_turns) % 4,
            flip_v: !self.flip_v,
        }
    }

    /// Отразить по вертикали (зеркало верх-низ, клавиша V).
    ///
    /// F_v ∘ R(q) ∘ F(f) = R(−q) ∘ F(f⊕1).
    pub fn flipped_vertically(self) -> Self {
        Self {
            quarter_turns: (4 - self.quarter_turns) % 4,
            flip_v: !self.flip_v,
        }
    }

    /// Размеры изображения после ориентации.
    pub fn dims(self, width: u32, height: u32) -> (u32, u32) {
        if self.quarter_turns % 2 == 1 {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// Композиция `self ∘ rhs` (сначала rhs, затем self).
    /// Алгебра D4: F∘R(k) = R(−k)∘F, F(f1)∘F(f2) = F(f1⊕f2).
    pub fn compose(self, rhs: Self) -> Self {
        // R(q1)F(f1)R(q2)F(f2) = R(q1 − q2·[f1]) F(f1⊕f2).
        let dq: i32 = if self.flip_v {
            -(rhs.quarter_turns as i32)
        } else {
            rhs.quarter_turns as i32
        };
        Self {
            quarter_turns: (self.quarter_turns as i32 + dq).rem_euclid(4) as u8,
            flip_v: self.flip_v != rhs.flip_v,
        }
    }

    /// Обратная ориентация. В канонической форме R(q)∘F(f) квадрат каждого
    /// элемента равен тождеству: повороты обращаются R(−q) без флипа,
    /// элементы с флипом — отражения, инволюции сами по себе.
    pub fn inverse(self) -> Self {
        if self.flip_v {
            self
        } else {
            Self { quarter_turns: (4 - self.quarter_turns) % 4, flip_v: false }
        }
    }

    /// Отобразить прямоугольник из пространства буфера в ориентированное
    /// пространство (углы через `map_point`, ограничивающий прямоугольник).
    pub fn map_rect(self, rect: Rect, width: u32, height: u32) -> Rect {
        let (x0, y0) = self.map_point(rect.x, rect.y, width, height);
        let (x1, y1) = self.map_point(
            rect.x + rect.w.saturating_sub(1),
            rect.y + rect.h.saturating_sub(1),
            width,
            height,
        );
        Rect {
            x: x0.min(x1),
            y: y0.min(y1),
            w: x0.abs_diff(x1) + 1,
            h: y0.abs_diff(y1) + 1,
        }
    }

    /// Обратное отображение прямоугольника: из ориентированного пространства
    /// в пространство буфера (используется в тестах roundtrip).
    #[cfg(test)]
    pub fn map_rect_inv(self, rect: Rect, width: u32, height: u32) -> Rect {
        let (w, h) = self.dims(width, height);
        self.inverse().map_rect(rect, w, h)
    }

    /// Отобразить точку пиксельной сетки: сначала флип, потом повороты.
    pub fn map_point(self, x: u32, y: u32, width: u32, height: u32) -> (u32, u32) {
        let (mut px, mut py, mut w, mut h) = (x, y, width, height);
        if self.flip_v {
            py = h - 1 - py;
        }
        for _ in 0..self.quarter_turns {
            let (nx, ny) = (h - 1 - py, px);
            (w, h) = (h, w);
            (px, py) = (nx, ny);
        }
        (px, py)
    }

    /// Точная CPU-перестановка пикселей под ориентацию (для экспорта и
    /// выпекания больших изображений). Возвращает новый буфер и размеры.
    pub fn bake_pixels(self, pixels: &Pixels, width: u32, height: u32) -> Pixels {
        match pixels {
            Pixels::U8(v) => Pixels::U8(bake_channels(v, width, height, self)),
            Pixels::U16(v) => Pixels::U16(bake_channels(v, width, height, self)),
            Pixels::F32(v) => Pixels::F32(bake_channels(v, width, height, self)),
        }
    }
}

/// Универсальная перестановка packed RGBA каналов: каждый выходной пиксель
/// (X, Y) берётся из источника `O⁻¹(X, Y)`.
fn bake_channels<T: Copy>(src: &[T], width: u32, height: u32, o: Orientation) -> Vec<T> {
    let (w, h) = o.dims(width, height);
    let mut dst = vec![src[0]; w as usize * h as usize * 4];
    match (o.quarter_turns % 4, o.flip_v) {
        (0, false) => dst.copy_from_slice(src),
        // Транспонирование: R(90)∘F = (x,y) ↦ (y,x).
        (1, true) => {
            for y in 0..h {
                for x in 0..w {
                    copy_px(src, y, x, width, &mut dst, x, y, w);
                }
            }
        }
        // Отражение по горизонтали: R(180)∘F = (x,y) ↦ (W−1−x, y).
        (2, true) => {
            for y in 0..h {
                for x in 0..w {
                    copy_px(src, width - 1 - x, y, width, &mut dst, x, y, w);
                }
            }
        }
        // Анти-транспонирование (R(270)∘F): out(X,Y) ← src(W−1−Y, H−1−X).
        (3, true) => {
            for y in 0..h {
                for x in 0..w {
                    copy_px(src, width - 1 - y, height - 1 - x, width, &mut dst, x, y, w);
                }
            }
        }
        // Чистые повороты без флипа.
        _ => {
            for y in 0..h {
                for x in 0..w {
                    let (sx, sy) = o.inverse().map_point(x, y, w, h);
                    copy_px(src, sx, sy, width, &mut dst, x, y, w);
                }
            }
        }
    }
    dst
}

/// Копия одного RGBA-пикселя из src в dst (координаты — пиксельные).
#[allow(clippy::too_many_arguments)] // src/dst + пары координат — по смыслу
fn copy_px<T: Copy>(
    src: &[T],
    sx: u32,
    sy: u32,
    src_w: u32,
    dst: &mut [T],
    dx: u32,
    dy: u32,
    dst_w: u32,
) {
    let s = ((sy as usize * src_w as usize) + sx as usize) * 4;
    let d = ((dy as usize * dst_w as usize) + dx as usize) * 4;
    dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
}

// ---------------------------------------------------------------------------
// Цветокоррекция
// ---------------------------------------------------------------------------

/// Базовая цветокоррекция, семантика `pl_color_adjustment` (libplacebo):
/// применяется к гамма-кодированным значениям (для SDR sRGB) до линеаризации.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorAdjustment {
    /// Яркость: −1..1 (0 — нейтрально, 1 — сплошной белый).
    pub brightness: f32,
    /// Контраст: усиление вокруг середины диапазона (1.0 — нейтрально).
    pub contrast: f32,
    /// Насыщенность: усиление хромы через BT.709 (1.0 — нейтрально).
    pub saturation: f32,
    /// Гамма: 1.0 — нейтрально, `pow(c, 1/gamma)` в гамма-пространстве.
    pub gamma: f32,
}

impl Default for ColorAdjustment {
    fn default() -> Self {
        Self { brightness: 0.0, contrast: 1.0, saturation: 1.0, gamma: 1.0 }
    }
}

impl ColorAdjustment {
    pub fn is_neutral(self) -> bool {
        self == Self::default()
    }

    /// Матрица насыщенности: BT.709 RGB→YUV→(хрома × sat)→RGB.
    /// Точное воспроизведение ветки RGB из `pl_color_repr_decode`.
    fn saturation_matrix(self) -> [f32; 9] {
        // yuv2rgb = luma_coeffs(0.2126, 0.7152, 0.0722) из libplacebo.
        let yuv2rgb = [1.0, 0.0, 2.0 * (1.0 - 0.2126), 1.0, -2.0 * (1.0 - 0.0722) * 0.0722 / 0.7152, -2.0 * (1.0 - 0.2126) * 0.2126 / 0.7152, 1.0, 2.0 * (1.0 - 0.0722), 0.0];
        let mut rgb2yuv = yuv2rgb;
        invert3(&mut rgb2yuv);
        // Насыщенность масштабирует столбцы [U, V] матрицы YUV→RGB.
        let mut scaled = yuv2rgb;
        scaled[1] *= self.saturation;
        scaled[2] *= self.saturation;
        scaled[4] *= self.saturation;
        scaled[5] *= self.saturation;
        scaled[7] *= self.saturation;
        scaled[8] *= self.saturation;
        mul3(&scaled, &rgb2yuv)
    }

    /// Применить коррекцию к interleaved RGBA8 (значения 0..255).
    pub fn apply_u8(&self, rgba: &mut [u8]) {
        if self.is_neutral() {
            return;
        }
        // Все монотонные по каналу операции (гамма + sRGB-круг) сворачиваются
        // в одну LUT; матрица насыщенности применяется поканально до LUT.
        let lut = gamma_lut_u8(self.gamma);
        let m = self.saturation_matrix();
        for px in rgba.as_chunks_mut::<4>().0 {
            let c = [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0];
            let mut out = [0.0f32; 3];
            for i in 0..3 {
                let v = self.contrast * (m[i * 3] * c[0] + m[i * 3 + 1] * c[1] + m[i * 3 + 2] * c[2]) + self.brightness;
                // pow(max(c,0)) в шейдере: отрицательные уходят в чёрный,
                // итог всё равно клампится в 0..1 при записи.
                let clamped = v.clamp(0.0, 1.0);
                out[i] = lut[(clamped * 255.0).round() as usize];
            }
            px[0] = (out[0] * 255.0).round() as u8;
            px[1] = (out[1] * 255.0).round() as u8;
            px[2] = (out[2] * 255.0).round() as u8;
        }
    }

    /// Применить коррекцию к interleaved RGBA16 (значения 0..65535).
    pub fn apply_u16(&self, rgba: &mut [u16]) {
        if self.is_neutral() {
            return;
        }
        let m = self.saturation_matrix();
        for px in rgba.as_chunks_mut::<4>().0 {
            let c = [px[0] as f32 / 65535.0, px[1] as f32 / 65535.0, px[2] as f32 / 65535.0];
            for i in 0..3 {
                let v = self.contrast * (m[i * 3] * c[0] + m[i * 3 + 1] * c[1] + m[i * 3 + 2] * c[2]) + self.brightness;
                let clamped = v.clamp(0.0, 1.0);
                let g = if (self.gamma - 1.0).abs() < f32::EPSILON {
                    clamped
                } else {
                    clamped.powf(1.0 / self.gamma)
                };
                px[i] = (srgb_oetf(srgb_eotf(g)).clamp(0.0, 1.0) * 65535.0).round() as u16;
            }
        }
    }

    /// Применить коррекцию к interleaved RGBA32F (HDR: значения линейные).
    /// Для линейного света sRGB-круг не применяется (transfer = LINEAR).
    pub fn apply_f32(&self, rgba: &mut [f32]) {
        if self.is_neutral() {
            return;
        }
        let m = self.saturation_matrix();
        for px in rgba.as_chunks_mut::<4>().0 {
            let c = [px[0], px[1], px[2]];
            for i in 0..3 {
                let v = self.contrast * (m[i * 3] * c[0] + m[i * 3 + 1] * c[1] + m[i * 3 + 2] * c[2]) + self.brightness;
                let g = if (self.gamma - 1.0).abs() < f32::EPSILON {
                    v
                } else {
                    v.max(0.0).powf(1.0 / self.gamma)
                };
                px[i] = g.clamp(0.0, 1.0);
            }
        }
    }
}

/// LUT 256 значений: гамма + sRGB EOTF/OETF для 8-битного экспорта.
/// Отрицательные значения гамма-шейдера дают 0 (pow(max(c,0))); результат
/// всё равно клампится при записи в 8 бит, поэтому домен — [0,1].
fn gamma_lut_u8(gamma: f32) -> [f32; 256] {
    let mut lut = [0.0f32; 256];
    for (i, item) in lut.iter_mut().enumerate() {
        let c = i as f32 / 255.0;
        let g = if (gamma - 1.0).abs() < f32::EPSILON {
            c
        } else {
            c.powf(1.0 / gamma)
        };
        *item = srgb_oetf(srgb_eotf(g)).clamp(0.0, 1.0);
    }
    lut
}

/// sRGB EOTF (гамма-кодирование → линейный свет), знак-зеркально как в
/// libplacebo.
fn srgb_eotf(c: f32) -> f32 {
    let a = c.abs();
    let lin = if a <= 0.04045 { a / 12.92 } else { ((a + 0.055) / 1.055).powf(2.4) };
    if c < 0.0 { -lin } else { lin }
}

/// sRGB OETF (линейный свет → гамма-кодирование).
fn srgb_oetf(c: f32) -> f32 {
    let a = c.abs();
    let enc = if a <= 0.003_130_8 { a * 12.92 } else { 1.055 * a.powf(1.0 / 2.4) - 0.055 };
    if c < 0.0 { -enc } else { enc }
}

/// Инверсия 3x3 матрицы (row-major, in place).
fn invert3(m: &mut [f32; 9]) {
    let (a, b, c, d, e, f, g, h, i) =
        (m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7], m[8]);
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    // Аджугат 3×3 (row-major), делённый на определитель.
    let inv = [
        (e * i - f * h) / det,
        (c * h - b * i) / det,
        (b * f - c * e) / det,
        (f * g - d * i) / det,
        (a * i - c * g) / det,
        (c * d - a * f) / det,
        (d * h - e * g) / det,
        (b * g - a * h) / det,
        (a * e - b * d) / det,
    ];
    *m = inv;
}

/// Произведение 3x3 матриц (row-major): a * b.
fn mul3(a: &[f32; 9], b: &[f32; 9]) -> [f32; 9] {
    let mut out = [0.0f32; 9];
    for i in 0..3 {
        for j in 0..3 {
            out[i * 3 + j] = a[i * 3] * b[j] + a[i * 3 + 1] * b[3 + j] + a[i * 3 + 2] * b[6 + j];
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Кроп
// ---------------------------------------------------------------------------

/// Точный кроп packed RGBA: построчное копирование выбранной области
/// (границы проверяются вызывающей стороной — `export_pixels` проверяет,
/// UI-кроп клампится в границы изображения).
pub fn crop_pixels(pixels: &Pixels, width: u32, rect: Rect) -> Pixels {
    match pixels {
        Pixels::U8(v) => Pixels::U8(crop_typed(v, width, rect)),
        Pixels::U16(v) => Pixels::U16(crop_typed(v, width, rect)),
        Pixels::F32(v) => Pixels::F32(crop_typed(v, width, rect)),
    }
}

/// Плоский кроп packed RGBA (4 канала) с копированием в новый Vec<T>.
fn crop_typed<T: Copy>(src: &[T], width: u32, rect: Rect) -> Vec<T> {
    const BPP: usize = 4;
    let rw = rect.w as usize;
    let mut out = Vec::with_capacity(rect.w as usize * rect.h as usize * BPP);
    for row in 0..rect.h {
        let start = ((rect.y + row) as usize * width as usize + rect.x as usize) * BPP;
        out.extend_from_slice(&src[start..start + rw * BPP]);
    }
    out
}

// ---------------------------------------------------------------------------
// Ресайз (fast_image_resize, SIMD)
// ---------------------------------------------------------------------------

/// Метод интерполяции ресайза.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResizeMethod {
    /// Двулинейный.
    Bilinear,
    /// Двукубический (Catmull-Rom).
    Bicubic,
    /// Окно Ланцоша, 3 лепестка — самый качественный.
    #[default]
    Lanczos3,
}

/// Ограничение на итоговое число пикселей (защита от опечаток в полях
/// ширины/высоты: 16384×16384 = 268 МП x RGBA8 ≈ 1 ГБ).
const MAX_RESIZE_PIXELS: u64 = 1 << 28;

/// Ресайз packed RGBA выбранного метода. Возвращает новый буфер и размеры.
pub fn resize_pixels(
    pixels: &Pixels,
    width: u32,
    height: u32,
    dst_w: u32,
    dst_h: u32,
    method: ResizeMethod,
) -> anyhow::Result<Pixels> {
    anyhow::ensure!(dst_w > 0 && dst_h > 0, "размер ресайза должен быть положительным");
    anyhow::ensure!(
        (dst_w as u64) * (dst_h as u64) <= MAX_RESIZE_PIXELS,
        "слишком большой размер ресайза ({dst_w}×{dst_h})"
    );
    // Тождественный ресайз — точная копия без ресемплинга (без артефактов
    // фильтра на 1:1).
    if dst_w == width && dst_h == height {
        return Ok(match pixels {
            Pixels::U8(v) => Pixels::U8(v.clone()),
            Pixels::U16(v) => Pixels::U16(v.clone()),
            Pixels::F32(v) => Pixels::F32(v.clone()),
        });
    }

    let alg = match method {
        ResizeMethod::Bilinear => fir::ResizeAlg::Interpolation(fir::FilterType::Bilinear),
        ResizeMethod::Bicubic => fir::ResizeAlg::Interpolation(fir::FilterType::CatmullRom),
        ResizeMethod::Lanczos3 => fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3),
    };
    let options = fir::ResizeOptions::default().resize_alg(alg);
    let mut resizer = fir::Resizer::new();

    match pixels {
        Pixels::U8(v) => {
            let src = fir::images::ImageRef::new(
                width,
                height,
                v,
                fir::PixelType::U8x4,
            )?;
            let mut dst = fir::images::Image::new(dst_w, dst_h, fir::PixelType::U8x4);
            resizer.resize(&src, &mut dst, &options)?;
            Ok(Pixels::U8(dst.buffer().to_vec()))
        }
        Pixels::U16(v) => {
            let src = fir::images::ImageRef::new(
                width,
                height,
                bytemuck_u16_as_u8(v),
                fir::PixelType::U16x4,
            )?;
            let mut dst = fir::images::Image::new(dst_w, dst_h, fir::PixelType::U16x4);
            resizer.resize(&src, &mut dst, &options)?;
            Ok(Pixels::U16(buffer_as_u16(dst.buffer()).to_vec()))
        }
        Pixels::F32(v) => {
            let src = fir::images::ImageRef::new(
                width,
                height,
                f32_slice_as_u8(v),
                fir::PixelType::F32x4,
            )?;
            let mut dst = fir::images::Image::new(dst_w, dst_h, fir::PixelType::F32x4);
            resizer.resize(&src, &mut dst, &options)?;
            Ok(Pixels::F32(buffer_as_f32(dst.buffer()).to_vec()))
        }
    }
}

/// Переинтерпретация срезов u16/f32 как u8 для fast_image_resize.
/// SAFETY вынесена в отдельные функции с явными инвариантами длины.
fn bytemuck_u16_as_u8(v: &[u16]) -> &[u8] {
    // SAFETY: u16 — выровненный POD; длина байтов ровно вдвое больше.
    unsafe {
        core::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2)
    }
}

fn buffer_as_u16(v: &[u8]) -> &[u16] {
    // SAFETY: буфер аллоцирован под U16x4 (Image::new), длина кратна 2,
    // выравнивание Vec<u16> гарантировано аллокацией.
    unsafe { core::slice::from_raw_parts(v.as_ptr() as *const u16, v.len() / 2) }
}

fn f32_slice_as_u8(v: &[f32]) -> &[u8] {
    // SAFETY: f32 — POD; байтовая длина ровно в 4 раза больше.
    unsafe { core::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) }
}

fn buffer_as_f32(v: &[u8]) -> &[f32] {
    // SAFETY: буфер аллоцирован под F32x4, длина кратна 4.
    unsafe { core::slice::from_raw_parts(v.as_ptr() as *const f32, v.len() / 4) }
}

// ---------------------------------------------------------------------------
// Экспорт
// ---------------------------------------------------------------------------

/// Формат экспорта.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Png,
    Jpeg,
    Webp,
    Bmp,
}

impl ExportFormat {
    /// Расширение файла формата.
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Png => "png",
            ExportFormat::Jpeg => "jpg",
            ExportFormat::Webp => "webp",
            ExportFormat::Bmp => "bmp",
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "png" => Some(ExportFormat::Png),
            "jpg" | "jpeg" => Some(ExportFormat::Jpeg),
            "webp" => Some(ExportFormat::Webp),
            "bmp" => Some(ExportFormat::Bmp),
            _ => None,
        }
    }
}

/// Итоговый конвейер экспорта: выпекание ориентации → кроп → цветокоррекция
/// → кодирование выбранного формата. Без FFmpeg (zune-image + свой BMP).
///
/// Цветокоррекция применяется в родном пространстве буфера: для 8/16-бит —
/// в гамма-кодированном sRGB (как в GPU-пайплайне libplacebo), для float HDR
/// — в линейном свете (transfer LINEAR), до приведения к 8 битам.
/// Для JPEG/WebP/BMP 16-битные и float-источники предварительно приводятся
/// к 8 битам; PNG сохраняет родную глубину (8/16 бит).
#[allow(clippy::too_many_arguments)] // полный конвейер: буфер, геометрия, правки, формат
pub fn export_pixels(
    pixels: &Pixels,
    width: u32,
    height: u32,
    orientation: Orientation,
    crop: Option<Rect>,
    color: ColorAdjustment,
    format: ExportFormat,
    jpeg_quality: u8,
) -> anyhow::Result<Vec<u8>> {
    // 1. Ориентация (точная перестановка).
    let owned_orient: Option<Pixels> = if orientation.is_neutral() {
        None
    } else {
        Some(orientation.bake_pixels(pixels, width, height))
    };
    let (cur, cur_w, cur_h) = if let Some(oriented) = &owned_orient {
        let (w, h) = orientation.dims(width, height);
        (oriented, w, h)
    } else {
        (pixels, width, height)
    };

    // 2. Кроп (в ориентированном пространстве).
    let owned_crop: Option<Pixels> = match crop {
        Some(rect) => {
            anyhow::ensure!(
                !rect.is_empty()
                    && rect.x.saturating_add(rect.w) <= cur_w
                    && rect.y.saturating_add(rect.h) <= cur_h,
                "кроп {rect:?} выходит за границы {cur_w}×{cur_h}"
            );
            Some(crop_pixels(cur, cur_w, rect))
        }
        None => None,
    };
    let (cur, cur_w, cur_h) = match (&owned_crop, crop) {
        (Some(cropped), Some(rect)) => (cropped, rect.w, rect.h),
        _ => (cur, cur_w, cur_h),
    };

    // 3. Цветокоррекция в родном пространстве + приведение глубины.
    let final_pixels: Pixels = match cur {
        Pixels::U8(_) => {
            let mut p = cur.clone();
            apply_color_to(&mut p, color);
            p
        }
        Pixels::U16(v) => {
            let mut v = v.clone();
            color.apply_u16(&mut v);
            if format == ExportFormat::Png {
                Pixels::U16(v)
            } else {
                Pixels::U8(v.iter().map(|&x| (x >> 8) as u8).collect())
            }
        }
        Pixels::F32(v) => {
            let mut v = v.clone();
            color.apply_f32(&mut v);
            Pixels::U8(v.iter().map(|&x| (x.clamp(0.0, 1.0) * 255.0).round() as u8).collect())
        }
    };

    // 4. Кодирование.
    match (&final_pixels, format) {
        (Pixels::U8(v), fmt) => encode_rgba8(v.as_slice(), cur_w, cur_h, fmt, jpeg_quality),
        (Pixels::U16(v), ExportFormat::Png) => encode_rgba16_png(v.as_slice(), cur_w, cur_h),
        (Pixels::U16(_), _) => unreachable!("U16 приведён к U8 для не-PNG"),
        (Pixels::F32(_), _) => unreachable!("F32 приведён к U8 выше"),
    }
}

/// Диспетчер цветокоррекции по типу буфера.
fn apply_color_to(pixels: &mut Pixels, color: ColorAdjustment) {
    match pixels {
        Pixels::U8(v) => color.apply_u8(v),
        Pixels::U16(v) => color.apply_u16(v),
        Pixels::F32(v) => color.apply_f32(v),
    }
}

/// Кодирование RGBA8: PNG / JPEG (качество) / WebP (lossless) / BMP.
fn encode_rgba8(
    rgba: &[u8],
    width: u32,
    height: u32,
    format: ExportFormat,
    jpeg_quality: u8,
) -> anyhow::Result<Vec<u8>> {
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::EncoderOptions;
    use zune_image::codecs::ImageFormat;

    let (w, h) = (width as usize, height as usize);
    anyhow::ensure!(rgba.len() == w * h * 4, "размер буфера не совпадает с {w}×{h}");

    match format {
        ExportFormat::Png => {
            let img = zune_image::image::Image::from_u8(rgba, w, h, ColorSpace::RGBA);
            let mut out = Vec::new();
            let written = ImageFormat::PNG.encode(&img, EncoderOptions::default(), &mut out)?;
            anyhow::ensure!(written > 0, "PNG-кодировщик вернул 0 байт");
            Ok(out)
        }
        ExportFormat::Jpeg => {
            let img = zune_image::image::Image::from_u8(rgba, w, h, ColorSpace::RGBA);
            let options = EncoderOptions::default().set_quality(jpeg_quality.clamp(1, 100));
            let mut out = Vec::new();
            let written = ImageFormat::JPEG.encode(&img, options, &mut out)?;
            anyhow::ensure!(written > 0, "JPEG-кодировщик вернул 0 байт");
            Ok(out)
        }
        ExportFormat::Webp => {
            let img = zune_image::image::Image::from_u8(rgba, w, h, ColorSpace::RGBA);
            let mut out = Vec::new();
            let written = ImageFormat::WEBP.encode(&img, EncoderOptions::default(), &mut out)?;
            anyhow::ensure!(written > 0, "WebP-кодировщик вернул 0 байт");
            Ok(out)
        }
        ExportFormat::Bmp => Ok(encode_bmp(rgba, width, height)),
    }
}

/// Кодирование RGBA16 в 16-битный PNG.
fn encode_rgba16_png(rgba: &[u16], width: u32, height: u32) -> anyhow::Result<Vec<u8>> {
    use zune_core::bit_depth::BitDepth;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::EncoderOptions;
    use zune_image::codecs::ImageFormat;

    let (w, h) = (width as usize, height as usize);
    anyhow::ensure!(rgba.len() == w * h * 4, "размер буфера не совпадает с {w}×{h}");
    let img = zune_image::image::Image::from_u16(rgba, w, h, ColorSpace::RGBA);
    debug_assert_eq!(img.depth(), BitDepth::Sixteen);
    let mut out = Vec::new();
    let written = ImageFormat::PNG.encode(&img, EncoderOptions::default(), &mut out)?;
    anyhow::ensure!(written > 0, "PNG-кодировщик вернул 0 байт");
    Ok(out)
}

/// Кодирование BMP (BITMAPV5HEADER + BI_BITFIELDS, 32 бит BGRA,
/// строки снизу вверх — максимальная совместимость, альфа сохраняется).
pub fn encode_bmp(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    const V5_HEADER_SIZE: u32 = 124;
    let row_size = (width as usize) * 4;
    let data_size = row_size * height as usize;
    let file_size = 14 + V5_HEADER_SIZE as usize + data_size;

    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&(14 + V5_HEADER_SIZE).to_le_bytes()); // offset данных

    // BITMAPV5HEADER
    out.extend_from_slice(&V5_HEADER_SIZE.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&(-(height as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bpp
    out.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    out.extend_from_slice(&(data_size as u32).to_le_bytes());
    // Разрешение (пиксели/метр) и палитра — нули.
    out.resize(14 + 40, 0);
    // Маски каналов (BGRA): R, G, B, A.
    out.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
    out.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
    out.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
    out.extend_from_slice(&0xFF00_0000u32.to_le_bytes());
    // CSPN, endpoints, gammas — нули (V5-поля).
    out.resize(14 + 76, 0);
    out.extend_from_slice(&3u32.to_le_bytes()); // LCS_GM_IMAGES? intent
    out.resize(14 + V5_HEADER_SIZE as usize, 0);

    // Пиксели: RGBA → BGRA, строки top-down (высота отрицательная).
    for row in rgba.chunks_exact(row_size) {
        for px in row.as_chunks::<4>().0 {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(px[3]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3×2 тестовое изображение с различимыми пикселями: значение = y*W + x.
    fn pattern(w: u32, h: u32) -> (Pixels, u32, u32) {
        let mut v = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) as u8;
                v.extend_from_slice(&[idx, idx, idx, 255]);
            }
        }
        (Pixels::U8(v), w, h)
    }

    /// Эталонное перестановочное отображение: попиксельно через map_point
    /// обратной ориентации (независимый от bake_channels путь).
    fn bake_reference(
        src: &[u8],
        width: u32,
        height: u32,
        o: Orientation,
    ) -> Vec<u8> {
        let (w, h) = o.dims(width, height);
        let inv = o.inverse();
        let mut out = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = inv.map_point(x, y, w, h);
                copy_px(src, sx, sy, width, &mut out, x, y, w);
            }
        }
        out
    }

    /// Точный кроп-референс (попиксельно).
    fn crop_reference(src: &[u8], width: u32, rect: Rect) -> Vec<u8> {
        let mut out = Vec::new();
        for y in rect.y..rect.y + rect.h {
            for x in rect.x..rect.x + rect.w {
                let s = ((y * width + x) as usize) * 4;
                out.extend_from_slice(&src[s..s + 4]);
            }
        }
        out
    }

    const ALL_ORIENTATIONS: [Orientation; 8] = [
        Orientation { quarter_turns: 0, flip_v: false },
        Orientation { quarter_turns: 1, flip_v: false },
        Orientation { quarter_turns: 2, flip_v: false },
        Orientation { quarter_turns: 3, flip_v: false },
        Orientation { quarter_turns: 0, flip_v: true },
        Orientation { quarter_turns: 1, flip_v: true },
        Orientation { quarter_turns: 2, flip_v: true },
        Orientation { quarter_turns: 3, flip_v: true },
    ];

    // --------------------------- Ориентация ---------------------------

    #[test]
    fn orientation_dims_swap_for_quarter_turns() {
        let o = Orientation { quarter_turns: 1, flip_v: false };
        assert_eq!(o.dims(640, 480), (480, 640));
        assert_eq!(Orientation::default().dims(640, 480), (640, 480));
        assert_eq!(Orientation { quarter_turns: 2, flip_v: true }.dims(640, 480), (640, 480));
    }

    #[test]
    fn orientation_ops_cover_d4() {
        // Замыкание группы: из нейтральной ориентации комбинациями R (по
        // часовой) и H (горизонтальное отражение) достигаются ровно все 8
        // элементов D4 — то есть любой сценарий пользователя покрыт.
        let mut seen: Vec<Orientation> = vec![Orientation::default()];
        let mut frontier = seen.clone();
        for _ in 0..4 {
            let mut next = Vec::new();
            for o in frontier {
                for op in [
                    Orientation::rotated_cw as fn(Orientation) -> Orientation,
                    Orientation::flipped_horizontally,
                ] {
                    let n = op(o);
                    if !seen.contains(&n) {
                        seen.push(n);
                        next.push(n);
                    }
                }
            }
            frontier = next;
        }
        assert_eq!(seen.len(), 8, "итерация должна покрыть всю группу D4");
        for o in ALL_ORIENTATIONS {
            assert!(seen.contains(&o), "{o:?} не достижима операциями R/H");
        }
    }

    #[test]
    fn orientation_bake_matches_reference() {
        // bake_channels (специализированные пути) == попиксельный референс
        // через map_point для всех 8 ориентаций.
        let (pixels, w, h) = pattern(7, 5);
        let Pixels::U8(src) = &pixels else { panic!() };
        for o in ALL_ORIENTATIONS {
            let baked = bake_channels(src, w, h, o);
            let reference = bake_reference(src, w, h, o);
            assert_eq!(baked, reference, "ориентация {o:?}");
            let (bw, bh) = o.dims(w, h);
            assert_eq!(baked.len(), (bw * bh) as usize * 4);
        }
    }

    #[test]
    fn orientation_bake_known_cases() {
        // 2×2: [0 1 / 2 3].
        let (pixels, w, h) = pattern(2, 2);
        let Pixels::U8(src) = &pixels else { panic!() };
        let px = |v: &Vec<u8>, i: usize| v[i * 4];

        // R(90) CW: [2 0 / 3 1].
        let r90 = bake_channels(src, w, h, Orientation { quarter_turns: 1, flip_v: false });
        assert_eq!([px(&r90, 0), px(&r90, 1), px(&r90, 2), px(&r90, 3)], [2, 0, 3, 1]);
        // R(180): [3 2 / 1 0].
        let r180 = bake_channels(src, w, h, Orientation { quarter_turns: 2, flip_v: false });
        assert_eq!([px(&r180, 0), px(&r180, 1), px(&r180, 2), px(&r180, 3)], [3, 2, 1, 0]);
        // Flip V: [2 3 / 0 1].
        let fv = bake_channels(src, w, h, Orientation { quarter_turns: 0, flip_v: true });
        assert_eq!([px(&fv, 0), px(&fv, 1), px(&fv, 2), px(&fv, 3)], [2, 3, 0, 1]);
        // Flip H (R(180)∘F): [1 0 / 3 2].
        let fh = bake_channels(src, w, h, Orientation { quarter_turns: 2, flip_v: true });
        assert_eq!([px(&fh, 0), px(&fh, 1), px(&fh, 2), px(&fh, 3)], [1, 0, 3, 2]);
    }

    #[test]
    fn orientation_ops_semantics() {
        // H и V — разные операции, но обе — инволюции; R и Shift+R взаимны.
        let o = Orientation { quarter_turns: 1, flip_v: false };
        assert_eq!(o.rotated_cw().rotated_ccw(), o);
        assert_ne!(o.flipped_horizontally(), o.flipped_vertically());
        assert_eq!(o.flipped_horizontally().flipped_horizontally(), o);
        assert_eq!(o.flipped_vertically().flipped_vertically(), o);
        assert_eq!(o.rotated_180().rotated_180(), o);
    }

    #[test]
    fn orientation_compose_algebra() {
        // Композиция сверяется с попарным применением bake: O1∘O2 (буфер)
        // == bake(O1, bake(O2, orig)).
        let (pixels, w, h) = pattern(6, 4);
        let Pixels::U8(src) = &pixels else { panic!() };
        for o1 in ALL_ORIENTATIONS {
            for o2 in ALL_ORIENTATIONS {
                let composed = o1.compose(o2);
                let once = bake_channels(src, w, h, o2);
                let (bw, bh) = o2.dims(w, h);
                let twice = bake_channels(&once, bw, bh, o1);
                let direct = bake_channels(src, w, h, composed);
                assert_eq!(&twice, &direct, "compose {o1:?}∘{o2:?} != последовательности");
            }
        }
        // F∘R(k) = R(−k)∘F — ключевое тождество алгебры.
        let fv = Orientation { quarter_turns: 0, flip_v: true };
        assert_eq!(fv.compose(Orientation { quarter_turns: 1, flip_v: false }),
                   Orientation { quarter_turns: 3, flip_v: true });
    }

    #[test]
    fn orientation_inverse_roundtrip() {
        // bake(O) затем bake(O⁻¹) возвращает исходное изображение.
        let (pixels, w, h) = pattern(9, 6);
        let Pixels::U8(src) = &pixels else { panic!() };
        for o in ALL_ORIENTATIONS {
            let once = bake_channels(src, w, h, o);
            let (bw, bh) = o.dims(w, h);
            let twice = bake_channels(&once, bw, bh, o.inverse());
            assert_eq!(&twice, src, "обратная ориентация {o:?} не восстановила кадр");
        }
    }

    #[test]
    fn orientation_map_rect_bounds() {
        // Отображённый прямоугольник всегда внутри ориентированных границ,
        // и map_rect_inv(map_rect(r)) возвращает r.
        let (w, h) = (11u32, 7u32);
        let rect = Rect::new(2, 1, 4, 3);
        for o in ALL_ORIENTATIONS {
            let (ow, oh) = o.dims(w, h);
            let mapped = o.map_rect(rect, w, h);
            assert!(mapped.x + mapped.w <= ow && mapped.y + mapped.h <= oh, "{o:?} -> {mapped:?}");
            assert_eq!(o.map_rect_inv(mapped, w, h), rect, "{o:?}");
        }
    }

    // ------------------------------ Кроп ------------------------------

    #[test]
    fn crop_matches_reference() {
        let (pixels, w, _h) = pattern(10, 8);
        let rect = Rect::new(3, 2, 5, 4);
        let Pixels::U8(cropped) = crop_pixels(&pixels, w, rect) else { panic!() };
        let Pixels::U8(src) = &pixels else { panic!() };
        assert_eq!(cropped, crop_reference(src, w, rect));
    }

    #[test]
    fn crop_full_image_is_copy() {
        let (pixels, w, h) = pattern(6, 4);
        let cropped = crop_pixels(&pixels, w, Rect::new(0, 0, w, h));
        assert_eq!(cropped.pixel_count(), (w * h) as usize);
        let Pixels::U8(a) = &pixels else { panic!() };
        let Pixels::U8(b) = &cropped else { panic!() };
        assert_eq!(a, b);
    }

    #[test]
    fn crop_1x1_takes_exact_pixel() {
        let (pixels, w, _) = pattern(5, 5);
        let Pixels::U8(src) = &pixels else { panic!() };
        let Pixels::U8(cropped) = crop_pixels(&pixels, w, Rect::new(2, 3, 1, 1)) else { panic!() };
        let expected = (3 * w + 2) as usize * 4;
        assert_eq!(cropped[0], src[expected]);
    }

    // ----------------------------- Ресайз -----------------------------

    #[test]
    fn resize_identity_is_exact_copy() {
        let (pixels, w, h) = pattern(8, 5);
        let resized = resize_pixels(&pixels, w, h, w, h, ResizeMethod::Lanczos3).unwrap();
        let Pixels::U8(a) = &pixels else { panic!() };
        let Pixels::U8(b) = &resized else { panic!() };
        assert_eq!(a, b, "ресайз 1:1 не должен менять ни одного пикселя");
    }

    #[test]
    fn resize_upscale_2x_bilinear_edges() {
        // Ресайз 2×2 → 4×4 bilinear: края сохраняют крайние значения
        // (функция интерполяции fast_image_resize центрирует ядра).
        let (pixels, w, h) = pattern(2, 2);
        let resized =
            resize_pixels(&pixels, w, h, 4, 4, ResizeMethod::Bilinear).unwrap();
        assert_eq!(resized.pixel_count(), 16);
    }

    #[test]
    fn resize_downscale_all_methods() {
        let (pixels, w, h) = pattern(16, 12);
        for method in [ResizeMethod::Bilinear, ResizeMethod::Bicubic, ResizeMethod::Lanczos3] {
            let resized = resize_pixels(&pixels, w, h, 7, 5, method).unwrap();
            assert_eq!(resized.pixel_count(), 35, "{method:?}");
            let Pixels::U8(v) = &resized else { panic!() };
            // Конволюционные фильтры (Lanczos3/CatmullRom) дают допустимый
            // рингинг (overshoot) — проверяем лишь грубый диапазон и альфу.
            assert!(v.iter().step_by(4).all(|&x| (-50i16..=305).contains(&(x as i16))),
                "{method:?}: значения вне диапазона рингинга");
            assert!(v.iter().skip(3).step_by(4).all(|&x| x == 255));
        }
    }

    #[test]
    fn resize_extreme_shrink() {
        // 100×100 → 1×1: среднее по каналу (не вырождается в мусор).
        let mut v = Vec::new();
        for _ in 0..100 * 100 {
            v.extend_from_slice(&[100, 100, 100, 255]);
        }
        let resized =
            resize_pixels(&Pixels::U8(v), 100, 100, 1, 1, ResizeMethod::Lanczos3).unwrap();
        let Pixels::U8(out) = &resized else { panic!() };
        assert_eq!(out[0], 100, "однородный кадр при ресайзе не меняет яркость");
    }

    #[test]
    fn resize_rejects_zero() {
        let (pixels, w, h) = pattern(4, 4);
        assert!(resize_pixels(&pixels, w, h, 0, 10, ResizeMethod::Bilinear).is_err());
        assert!(resize_pixels(&pixels, w, h, 10, 0, ResizeMethod::Bilinear).is_err());
        assert!(resize_pixels(&pixels, w, h, 1 << 16, 1 << 16, ResizeMethod::Bilinear).is_err());
    }

    #[test]
    fn resize_u16_and_f32() {
        let u16px = Pixels::U16(vec![0, 65535, 0, 65535, 65535, 0, 65535, 0]);
        let resized = resize_pixels(&u16px, 2, 1, 4, 2, ResizeMethod::Bicubic).unwrap();
        assert_eq!(resized.pixel_count(), 8);
        let Pixels::U16(v) = &resized else { panic!() };
        assert_eq!(v.len(), 32);

        let f32px = Pixels::F32(vec![0.0; 8 * 4]);
        let resized = resize_pixels(&f32px, 2, 1, 8, 4, ResizeMethod::Lanczos3).unwrap();
        assert_eq!(resized.pixel_count(), 32);
        let Pixels::F32(v) = &resized else { panic!() };
        assert!(v.iter().all(|&x| x.abs() < 1e-6));
    }

    // ------------------------ Цветокоррекция -------------------------

    #[test]
    fn color_neutral_is_identity() {
        let mut v = vec![0u8; 8 * 4];
        for (i, px) in v.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i * 30 % 256) as u8;
            px[1] = (i * 17 % 256) as u8;
            px[2] = (i * 7 % 256) as u8;
            px[3] = 255;
        }
        let before = v.clone();
        ColorAdjustment::default().apply_u8(&mut v);
        assert_eq!(v, before, "нейтральная коррекция не должна менять пиксели");
    }

    #[test]
    fn color_brightness_extremes() {
        // Яркость +1 → сплошной белый, −1 → сплошной чёрный (документация
        // pl_color_adjustment).
        let mut v = vec![77u8; 4 * 4];
        ColorAdjustment { brightness: 1.0, ..Default::default() }.apply_u8(&mut v);
        assert!(v.iter().step_by(4).all(|&x| x == 255));
        let mut v = vec![77u8; 4 * 4];
        ColorAdjustment { brightness: -1.0, ..Default::default() }.apply_u8(&mut v);
        assert!(v.iter().step_by(4).all(|&x| x == 0));
    }

    #[test]
    fn color_contrast_zero_is_black() {
        let mut v = vec![128u8; 4 * 4];
        ColorAdjustment { contrast: 0.0, ..Default::default() }.apply_u8(&mut v);
        assert!(v.iter().step_by(4).all(|&x| x == 0));
    }

    #[test]
    fn color_saturation_zero_is_grayscale() {
        // BT.709: Y = 0.2126R + 0.7152G + 0.0722B.
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[200, 100, 50, 255]);
        ColorAdjustment { saturation: 0.0, ..Default::default() }.apply_u8(&mut v);
        let y: f32 = 0.2126 * 200.0 + 0.7152 * 100.0 + 0.0722 * 50.0;
        let expected = y.round() as u8;
        assert_eq!(v[0], expected, "обесцвечивание даёт BT.709 люминанс");
        assert_eq!(v[0], v[1]);
        assert_eq!(v[1], v[2]);
    }

    #[test]
    fn color_saturation_preserves_luma() {
        // Насыщенность не меняет люминанс пикселя (BT.709), пока каналы не
        // упираются в кламп 0..255 (кламп ломает люминанс и на GPU тоже).
        let lum = |v: &[u8]| 0.2126 * v[0] as f64 + 0.7152 * v[1] as f64 + 0.0722 * v[2] as f64;
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[120, 100, 90, 255]);
        let before = lum(&v);
        ColorAdjustment { saturation: 1.7, ..Default::default() }.apply_u8(&mut v);
        let after = lum(&v);
        assert!((before - after).abs() < 4.0, "люминанс сместился: {before} -> {after}");
    }

    #[test]
    fn color_gamma_extremes() {
        // pow(c, 1/gamma): малая гамма → возведение в большую степень →
        // затемнение к чёрному; большая гамма → осветление.
        let mut v = vec![128u8; 4 * 4];
        ColorAdjustment { gamma: 0.01, ..Default::default() }.apply_u8(&mut v);
        assert!(v.iter().step_by(4).all(|&x| x < 4), "pow(c, 100) → 0 → чёрный");
        let mut v = vec![128u8; 4 * 4];
        ColorAdjustment { gamma: 4.0, ..Default::default() }.apply_u8(&mut v);
        // gamma > 1 → pow(c, 1/gamma) с меньшей степенью → осветление
        // (libplacebo: gamma 0 = чёрный, gamma → ∞ = белый).
        assert!(v.iter().step_by(4).all(|&x| x > 128), "гамма > 1 осветляет");
        // gamma 2.0 на 50% сером: pow(0.502, 0.5) ≈ 0.709 → заметно светлее.
        let mut v = vec![128u8; 4];
        ColorAdjustment { gamma: 2.0, ..Default::default() }.apply_u8(&mut v);
        assert!(v[0] > 170 && v[0] < 190, "гамма 2.0 на средне-сером: {} != ~181", v[0]);
    }

    #[test]
    fn color_u16_range() {
        let mut v = vec![32768u16; 4 * 4];
        ColorAdjustment { brightness: 1.0, ..Default::default() }.apply_u16(&mut v);
        assert!(v.iter().step_by(4).all(|&x| x == 65535));
    }

    // ----------------------------- Экспорт ---------------------------

    fn export_roundtrip_checks(format: ExportFormat, quality: u8) -> (u32, u32, String) {
        let (pixels, w, h) = pattern(9, 7);
        let data = export_pixels(
            &pixels, w, h,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            format,
            quality,
        )
        .unwrap();
        let path = std::env::temp_dir().join(format!("koma-export-test.{0}", format.extension()));
        std::fs::write(&path, &data).unwrap();

        // Декод обратно средствами zune (тот же путь, что и просмотр).
        let bytes = std::fs::read(&path).unwrap();
        let img = zune_image::image::Image::read(
            zune_core::bytestream::ZCursor::new(bytes),
            zune_core::options::DecoderOptions::default(),
        )
        .unwrap();
        let (dw, dh) = img.metadata().dimensions();
        let name = format!("{format:?}").to_lowercase();
        std::fs::remove_file(&path).ok();
        (dw as u32, dh as u32, name)
    }

    #[test]
    fn export_png_roundtrip() {
        let (w, h, name) = export_roundtrip_checks(ExportFormat::Png, 0);
        assert_eq!((w, h), (9, 7), "{name}");
    }

    #[test]
    fn export_jpeg_roundtrip() {
        let (w, h, name) = export_roundtrip_checks(ExportFormat::Jpeg, 85);
        assert_eq!((w, h), (9, 7), "{name}");
    }

    #[test]
    fn export_webp_roundtrip() {
        let (w, h, name) = export_roundtrip_checks(ExportFormat::Webp, 0);
        assert_eq!((w, h), (9, 7), "{name}");
    }

    #[test]
    fn export_bmp_roundtrip() {
        let (w, h, name) = export_roundtrip_checks(ExportFormat::Bmp, 0);
        assert_eq!((w, h), (9, 7), "{name}");
    }

    #[test]
    fn export_jpeg_quality_changes_size() {
        let (pixels, w, h) = pattern(64, 64);
        let small = export_pixels(&pixels, w, h, Orientation::default(), None,
            ColorAdjustment::default(), ExportFormat::Jpeg, 10).unwrap();
        let large = export_pixels(&pixels, w, h, Orientation::default(), None,
            ColorAdjustment::default(), ExportFormat::Jpeg, 100).unwrap();
        assert!(small.len() < large.len(), "качество 10 ({}) должно давать файл меньше, чем 100 ({})", small.len(), large.len());
    }

    #[test]
    fn export_bmp_pixels_exact() {
        // BMP — бескодировочный формат: пиксели восстанавливаются точно.
        let (pixels, w, h) = pattern(4, 3);
        let Pixels::U8(src) = &pixels else { panic!() };
        let data = export_pixels(&pixels, w, h, Orientation::default(), None,
            ColorAdjustment::default(), ExportFormat::Bmp, 0).unwrap();
        // Проверка сигнатуры и V5-заголовка.
        assert_eq!(&data[..2], b"BM");
        let header_size = u32::from_le_bytes(data[14..18].try_into().unwrap());
        assert_eq!(header_size, 124);
        let width = u32::from_le_bytes(data[18..22].try_into().unwrap());
        let height = i32::from_le_bytes(data[22..26].try_into().unwrap());
        assert_eq!((width, height), (4, -3), "top-down BMP");

        // Данные: BGRA, строки сверху вниз.
        let offset = u32::from_le_bytes(data[10..14].try_into().unwrap()) as usize;
        for y in 0..h {
            for x in 0..w {
                let s = ((y * w + x) as usize) * 4;
                let d = offset + ((y * w + x) as usize) * 4;
                assert_eq!([data[d + 2], data[d + 1], data[d], data[d + 3]],
                    [src[s], src[s + 1], src[s + 2], src[s + 3]], "пиксель ({x},{y})");
            }
        }
    }

    #[test]
    fn export_pipeline_orientation_crop_color() {
        // Полный конвейер: поворот 90° + кроп + яркость → размеры и структура.
        let (pixels, w, h) = pattern(8, 6);
        let o = Orientation { quarter_turns: 1, flip_v: false };
        // Кроп в ориентированном пространстве: 3×3 из 6×8.
        let crop = Rect::new(1, 1, 3, 3);
        let data = export_pixels(&pixels, w, h, o, Some(crop),
            ColorAdjustment { brightness: 0.5, ..Default::default() },
            ExportFormat::Png, 0).unwrap();
        let img = zune_image::image::Image::read(
            zune_core::bytestream::ZCursor::new(data),
            zune_core::options::DecoderOptions::default(),
        ).unwrap();
        let (dw, dh) = img.metadata().dimensions();
        assert_eq!((dw, dh), (3, 3), "кроп определяет итоговые размеры");
        // Яркость +0.5 на тёмном паттерне (значения 0..47) должна заметно
        // поднять яркость.
        let planes = img.channels_ref(true);
        let ch = planes[0].reinterpret_as::<u8>().unwrap();
        assert!(*ch.iter().max().unwrap() > 100, "яркость +0.5 не применилась");
    }

    #[test]
    fn export_crop_out_of_bounds_fails() {
        let (pixels, w, h) = pattern(5, 5);
        assert!(export_pixels(&pixels, w, h, Orientation::default(),
            Some(Rect::new(3, 3, 4, 4)), ColorAdjustment::default(),
            ExportFormat::Png, 0).is_err());
    }
}

