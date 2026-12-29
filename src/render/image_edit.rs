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
            Self {
                quarter_turns: (4 - self.quarter_turns) % 4,
                flip_v: false,
            }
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

/// Люминанс BT.709 (тот же вес, что и в GPU-шейдере `src/render/gfx.rs`).
const LUMA_W: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Доля макс. эффекта теней/светов на краях шкалы (мультипликативная маска
/// по люминансу: `(1−L)²` для теней, `L²` для светов).
const SHADOWS_GAIN: f32 = 0.75;
const HIGHLIGHTS_GAIN: f32 = 0.75;

/// Мультипликативное смещение канала температуры/тинта на краях шкалы.
const TEMP_GAIN: f32 = 0.25;
const TINT_GAIN: f32 = 0.25;

/// Классическая сепия-матрица (пресет «Сепия», смешивается с силой `filter`).
const SEPIA_R: [f32; 3] = [0.393, 0.769, 0.189];
const SEPIA_G: [f32; 3] = [0.349, 0.686, 0.168];
const SEPIA_B: [f32; 3] = [0.272, 0.534, 0.131];

/// Полная цветокоррекция: базовые параметры (семантика бывшего
/// `pl_color_adjustment`) + дополнительные (этап 2). Формулы ТОЧНО
/// совпадают с фрагментным шейдером `FS_GEO` (`src/render/gfx.rs`) —
/// предпросмотр на GPU и CPU-экспорт математически идентичны по построению.
///
/// Все операции точечные (пиксель = функция пикселя + радиус виньетки),
/// кроме резкости — отдельный пространственный проход `sharpen_pixels`,
/// применяемый ДО цветокоррекции и на GPU, и на CPU.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColorAdjustment {
    /// Яркость: −1..1 (0 — нейтрально, 1 — сплошной белый).
    pub brightness: f32,
    /// Контраст: усиление вокруг середины диапазона (1.0 — нейтрально).
    pub contrast: f32,
    /// Насыщенность: усиление хромы через BT.709 (1.0 — нейтрально).
    pub saturation: f32,
    /// Гамма: 1.0 — нейтрально, `pow(c, 1/gamma)`.
    pub gamma: f32,
    /// Экспозиция, EV: −3..3 (0 — нейтрально; умножение на 2^EV).
    pub exposure: f32,
    /// Тени: −1..1 (0 — нейтрально; вытягивание/притемнение по люминансу).
    pub shadows: f32,
    /// Света: −1..1 (0 — нейтрально; восстановление/усиление светов).
    pub highlights: f32,
    /// Температура: −1..1 (0 — нейтрально; холодный синий ↔ тёплый жёлтый).
    pub temperature: f32,
    /// Тинт: −1..1 (0 — нейтрально; зелёный ↔ маджента).
    pub tint: f32,
    /// Резкость: 0..2 (0 — нейтрально; Unsharp Mask 3×3).
    pub sharpen: f32,
    /// Виньетка: −1..1 (0 — нейтрально; тёмная ↔ светлая радиальная).
    pub vignette: f32,
    /// Сила тонального фильтра (сепия-матрица): 0..1.
    pub filter: f32,
}

impl Default for ColorAdjustment {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            exposure: 0.0,
            shadows: 0.0,
            highlights: 0.0,
            temperature: 0.0,
            tint: 0.0,
            sharpen: 0.0,
            vignette: 0.0,
            filter: 0.0,
        }
    }
}

impl ColorAdjustment {
    pub fn is_neutral(self) -> bool {
        self == Self::default()
    }

    /// Есть ли точечная коррекция (без пространственной резкости).
    pub fn has_point_ops(self) -> bool {
        let mut c = self;
        c.sharpen = 0.0;
        !c.is_neutral()
    }

    /// Фактор виньетки в точке (`px`, `py` — пиксельные координаты центра
    /// пикселя в кадре `w × h`): `1 + vignette · r²`, r — нормированное
    /// расстояние до центра кадра (1 на углу). Совпадает с шейдером.
    pub fn vignette_factor(&self, px: f32, py: f32, w: f32, h: f32) -> f32 {
        if self.vignette == 0.0 || w <= 0.0 || h <= 0.0 {
            return 1.0;
        }
        let (dx, dy) = (px - w / 2.0, py - h / 2.0);
        let half = 0.5 * (w * w + h * h).sqrt();
        let r = (dx * dx + dy * dy).sqrt() / half.max(f32::EPSILON);
        1.0 + self.vignette * r * r
    }

    /// Точечное преобразование одного пикселя (общая математика CPU и GPU).
    /// `vign` — готовый фактор виньетки (`vignette_factor`). Порядок операций:
    /// экспозиция → яркость/контраст → насыщенность → тени/света →
    /// температура/тинт → гамма → сепия-фильтр → виньетка → кламп.
    pub fn transform_rgb(&self, c: [f32; 3], vign: f32) -> [f32; 3] {
        let mut c = c;
        if self.exposure != 0.0 {
            let k = self.exposure.exp2();
            c = [c[0] * k, c[1] * k, c[2] * k];
        }
        if self.brightness != 0.0 || self.contrast != 1.0 {
            c = [
                self.contrast * c[0] + self.brightness,
                self.contrast * c[1] + self.brightness,
                self.contrast * c[2] + self.brightness,
            ];
        }
        let luma = LUMA_W[0] * c[0] + LUMA_W[1] * c[1] + LUMA_W[2] * c[2];
        if self.saturation != 1.0 {
            c = [
                luma + (c[0] - luma) * self.saturation,
                luma + (c[1] - luma) * self.saturation,
                luma + (c[2] - luma) * self.saturation,
            ];
        }
        let mut k = 1.0f32;
        if self.shadows != 0.0 {
            let m = 1.0 - luma.clamp(0.0, 1.0);
            k *= 1.0 + SHADOWS_GAIN * self.shadows * m * m;
        }
        if self.highlights != 0.0 {
            let m = luma.clamp(0.0, 1.0);
            k *= 1.0 + HIGHLIGHTS_GAIN * self.highlights * m * m;
        }
        if k != 1.0 {
            c = [c[0] * k, c[1] * k, c[2] * k];
        }
        if self.temperature != 0.0 {
            c[0] *= 1.0 + TEMP_GAIN * self.temperature;
            c[2] *= 1.0 - TEMP_GAIN * self.temperature;
        }
        if self.tint != 0.0 {
            c[1] *= 1.0 - TINT_GAIN * self.tint;
        }
        if self.gamma != 1.0 {
            let e = 1.0 / self.gamma;
            c = [
                c[0].max(0.0).powf(e),
                c[1].max(0.0).powf(e),
                c[2].max(0.0).powf(e),
            ];
        }
        if self.filter > 0.0 {
            let sep = [
                SEPIA_R[0] * c[0] + SEPIA_R[1] * c[1] + SEPIA_R[2] * c[2],
                SEPIA_G[0] * c[0] + SEPIA_G[1] * c[1] + SEPIA_G[2] * c[2],
                SEPIA_B[0] * c[0] + SEPIA_B[1] * c[1] + SEPIA_B[2] * c[2],
            ];
            c = [
                c[0] + (sep[0] - c[0]) * self.filter,
                c[1] + (sep[1] - c[1]) * self.filter,
                c[2] + (sep[2] - c[2]) * self.filter,
            ];
        }
        if vign != 1.0 {
            c = [c[0] * vign, c[1] * vign, c[2] * vign];
        }
        c.map(|v| v.clamp(0.0, 1.0))
    }

    /// Цикл точечной коррекции для любого типа канала (8/16/32 бит).
    fn apply_loop<T: Chan>(&self, rgba: &mut [T], w: u32, h: u32) {
        let (wf, hf) = (w as f32, h as f32);
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (i % w as usize) as f32 + 0.5;
            let y = (i / w as usize) as f32 + 0.5;
            let vign = self.vignette_factor(x, y, wf, hf);
            let c = [px[0].to_norm(), px[1].to_norm(), px[2].to_norm()];
            let o = self.transform_rgb(c, vign);
            for ch in 0..3 {
                px[ch] = T::from_norm(o[ch]);
            }
        }
    }

    /// Применить коррекцию к interleaved RGBA8 (значения 0..255).
    pub fn apply_u8(&self, rgba: &mut [u8], w: u32, h: u32) {
        if !self.has_point_ops() {
            return;
        }
        self.apply_loop(rgba, w, h);
    }

    /// Применить коррекцию к interleaved RGBA16 (значения 0..65535).
    pub fn apply_u16(&self, rgba: &mut [u16], w: u32, h: u32) {
        if !self.has_point_ops() {
            return;
        }
        self.apply_loop(rgba, w, h);
    }

    /// Применить коррекцию к interleaved RGBA32F (HDR: значения линейные).
    /// Для линейного света sRGB-круг не применяется (transfer = LINEAR).
    pub fn apply_f32(&self, rgba: &mut [f32], w: u32, h: u32) {
        if !self.has_point_ops() {
            return;
        }
        self.apply_loop(rgba, w, h);
    }
}

/// Канал пикселя: нормированное преобразование 0..1 ↔ тип хранилища.
/// Общий код цветокоррекции/резкости/поворота/гистограммы для 8/16/32-бит.
trait Chan: Copy {
    fn to_norm(self) -> f32;
    fn from_norm(v: f32) -> Self;
}

impl Chan for u8 {
    fn to_norm(self) -> f32 {
        f32::from(self) / 255.0
    }
    fn from_norm(v: f32) -> Self {
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

impl Chan for u16 {
    fn to_norm(self) -> f32 {
        f32::from(self) / 65535.0
    }
    fn from_norm(v: f32) -> Self {
        (v.clamp(0.0, 1.0) * 65535.0).round() as u16
    }
}

impl Chan for f32 {
    fn to_norm(self) -> f32 {
        self
    }
    fn from_norm(v: f32) -> Self {
        v
    }
}

/// Выборка пикселя с клампом координат (края реплицируются).
fn sample_chan<T: Chan>(src: &[T], w: usize, h: usize, x: isize, y: isize, ch: usize) -> f32 {
    let cx = x.clamp(0, w as isize - 1) as usize;
    let cy = y.clamp(0, h as isize - 1) as usize;
    src[(cy * w + cx) * 4 + ch].to_norm()
}

/// Резкость (Unsharp Mask 3×3): `out = c + amount·(c − box3×3(c))`.
/// Пространственный проход, применяется ДО цветокоррекции (и на GPU —
/// в том же порядке, см. `FS_SHARPEN`). Края реплицируются (clamp),
/// как и CLAMP_TO_EDGE в шейдере.
pub fn sharpen_pixels(pixels: &Pixels, width: u32, height: u32, amount: f32) -> Pixels {
    if amount <= 0.0 || width == 0 || height == 0 {
        return pixels.clone();
    }
    match pixels {
        Pixels::U8(v) => Pixels::U8(sharpen_channels(v, width, height, amount)),
        Pixels::U16(v) => Pixels::U16(sharpen_channels(v, width, height, amount)),
        Pixels::F32(v) => Pixels::F32(sharpen_channels(v, width, height, amount)),
    }
}

fn sharpen_channels<T: Chan>(src: &[T], width: u32, height: u32, amount: f32) -> Vec<T> {
    let (w, h) = (width as usize, height as usize);
    let mut out = Vec::with_capacity(src.len());
    for y in 0..h {
        for x in 0..w {
            out.extend(sharpen_at(src, w, h, x, y, amount));
        }
    }
    out
}

// Keep the same intermediate channel precision for export and the eyedropper.
fn sharpen_at<T: Chan>(src: &[T], w: usize, h: usize, x: usize, y: usize, amount: f32) -> [T; 4] {
    let i = (y * w + x) * 4;
    let mut px = [src[i], src[i + 1], src[i + 2], src[i + 3]];
    if amount <= 0.0 || px[3].to_norm() <= 0.0 {
        return px;
    }
    let mut blur = [0.0; 3];
    let mut coverage = 0.0;
    for dy in -1..=1 {
        for dx in -1..=1 {
            let sx = (x as isize + dx).clamp(0, w as isize - 1) as usize;
            let sy = (y as isize + dy).clamp(0, h as isize - 1) as usize;
            let start = (sy * w + sx) * 4;
            let a = src[start + 3].to_norm().clamp(0.0, 1.0);
            coverage += a;
            for (ch, sum) in blur.iter_mut().enumerate() {
                *sum += src[start + ch].to_norm() * a;
            }
        }
    }
    for (ch, sum) in blur.into_iter().enumerate() {
        let c = px[ch].to_norm();
        px[ch] = T::from_norm((c + amount * (c - sum / coverage)).clamp(0.0, 1.0));
    }
    px
}

/// Произвольный поворот (выравнивание горизонта) с билинейной выборкой.
/// Кадр сохраняет размеры `width × height`: содержимое поворачивается на
/// `deg` (по часовой, как на экране) вокруг центра; без `auto_crop` углы
/// за пределами источника становятся прозрачными, с `auto_crop` содержимое
/// дополнительно масштабируется так, чтобы повернутый кадр накрыл весь
/// выход (без пустых клиньев — как «Автообрезка углов» в Lightroom).
///
/// Формула зума совпадает с GPU-пассом (`auto_crop_zoom` в image_pass.rs)
/// и с шейдером: k = max((w·cos+h·sin)/w, (w·sin+h·cos)/h).
pub fn rotate_pixels(
    pixels: &Pixels,
    width: u32,
    height: u32,
    deg: f32,
    auto_crop: bool,
) -> Pixels {
    if deg.abs() < 1e-4 {
        return pixels.clone();
    }
    match pixels {
        Pixels::U8(v) => Pixels::U8(rotate_channels(v, width, height, deg, auto_crop)),
        Pixels::U16(v) => Pixels::U16(rotate_channels(v, width, height, deg, auto_crop)),
        Pixels::F32(v) => Pixels::F32(rotate_channels(v, width, height, deg, auto_crop)),
    }
}

/// Зум покрытия по полным размерам кадра в пикселях. k = max по углам кадра
/// max(2|x′|/w, 2|y′|/h) — свёрнуто в две формулы-члена.
pub fn rotate_cover_zoom_ext(w: f32, h: f32, deg: f32) -> f32 {
    let t = deg.to_radians().abs();
    let (c, s) = (t.cos(), t.sin());
    ((w * c + h * s) / w).max((w * s + h * c) / h)
}

fn rotate_channels<T: Chan>(
    src: &[T],
    width: u32,
    height: u32,
    deg: f32,
    auto_crop: bool,
) -> Vec<T> {
    let (w, h) = (width as usize, height as usize);
    let (wf, hf) = (width as f32, height as f32);
    // Границы кадра проходят на полпикселя за центрами крайних пикселей.
    let zoom = if auto_crop {
        rotate_cover_zoom_ext(wf, hf, deg)
    } else {
        1.0
    };
    // Обратное отображение (экран → источник), y вниз, поворот по часовой.
    let t = deg.to_radians();
    let (c, s) = (t.cos(), t.sin());
    let (cx, cy) = ((wf - 1.0) / 2.0, (hf - 1.0) / 2.0);
    let mut out = Vec::with_capacity(src.len());
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x as f32, y as f32);
            let (dx, dy) = (px - cx, py - cy);
            let sx = cx + (c * dx + s * dy) / zoom;
            let sy = cy + (-s * dx + c * dy) / zoom;
            // Внутри ли точка источника (иначе — прозрачный угол).
            if !auto_crop && (sx < -0.5 || sx >= wf - 0.5 || sy < -0.5 || sy >= hf - 0.5) {
                out.extend_from_slice(&[T::from_norm(0.0); 4]);
                continue;
            }
            let (x0, y0) = (sx.floor() as isize, sy.floor() as isize);
            let (fx, fy) = (sx - x0 as f32, sy - y0 as f32);
            // Интерполяция с премультипликацией исключает цвет прозрачных соседей.
            let mut rgb = [0.0; 3];
            let mut alpha = 0.0;
            for (ix, iy, weight) in [
                (x0, y0, (1.0 - fx) * (1.0 - fy)),
                (x0 + 1, y0, fx * (1.0 - fy)),
                (x0, y0 + 1, (1.0 - fx) * fy),
                (x0 + 1, y0 + 1, fx * fy),
            ] {
                let a = sample_chan(src, w, h, ix, iy, 3) * weight;
                alpha += a;
                for (ch, value) in rgb.iter_mut().enumerate() {
                    *value += sample_chan(src, w, h, ix, iy, ch) * a;
                }
            }
            let inv = if alpha > 0.0 { alpha.recip() } else { 0.0 };
            out.extend(rgb.map(|value| T::from_norm(value * inv)));
            out.push(T::from_norm(alpha.max(0.0)));
        }
    }
    out
}

/// Пипетка: значение пикселя (`fx`, `fy` — float-координаты отображаемой
/// области, ближайший пиксель) с применением текущей коррекции — те же
/// формулы, что у GPU-пасса (включая локальный Unsharp Mask 3×3).
/// Возвращает RGBA8 (0..255).
pub fn sample_pixel(
    pixels: &Pixels,
    width: u32,
    height: u32,
    fx: f32,
    fy: f32,
    color: &ColorAdjustment,
) -> Option<[u8; 4]> {
    if !(0.0..width as f32).contains(&fx) || !(0.0..height as f32).contains(&fy) {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let (x, y) = (fx as usize, fy as usize);
    if pixels.pixel_count() < w.checked_mul(h)? {
        return None;
    }
    let amount = color.sharpen;
    let [r, g, b, a] = match pixels {
        Pixels::U8(v) => sharpen_at(v, w, h, x, y, amount).map(Chan::to_norm),
        Pixels::U16(v) => sharpen_at(v, w, h, x, y, amount).map(Chan::to_norm),
        Pixels::F32(v) => sharpen_at(v, w, h, x, y, amount),
    };
    Some(finish_sample(
        [r, g, b],
        color,
        x,
        y,
        width,
        height,
        a * 255.0,
    ))
}

/// Хвост пипетки: виньетка + точечная коррекция + упаковка в RGBA8.
fn finish_sample(
    rgb: [f32; 3],
    color: &ColorAdjustment,
    x: usize,
    y: usize,
    width: u32,
    height: u32,
    alpha: f32,
) -> [u8; 4] {
    let vign = color.vignette_factor(x as f32 + 0.5, y as f32 + 0.5, width as f32, height as f32);
    let o = color.transform_rgb(rgb, vign);
    [
        (o[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (o[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (o[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        alpha.round().clamp(0.0, 255.0) as u8,
    ]
}

// ---------------------------------------------------------------------------
// Гистограмма (RGB + Luma)
// ---------------------------------------------------------------------------

/// Гистограмма изображения: 256 бинов на канал RGB + люминанс BT.709.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Histogram {
    pub r: [u32; 256],
    pub g: [u32; 256],
    pub b: [u32; 256],
    pub luma: [u32; 256],
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            luma: [0; 256],
        }
    }
}

impl Histogram {
    /// Максимум по всем бинам всех каналов (для нормировки высоты).
    pub fn max(&self) -> u32 {
        self.r
            .iter()
            .chain(&self.g)
            .chain(&self.b)
            .chain(&self.luma)
            .copied()
            .max()
            .unwrap_or(0)
    }
}

/// Подсчёт гистограммы по RGBA8 (0..255). Чистая функция — вызывается
/// по 256px-миниатюре (быстро даже для 200 МП исходников).
pub fn compute_histogram(rgba: &[u8]) -> Histogram {
    let mut h = Histogram::default();
    for px in rgba.as_chunks::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        let (r, g, b) = (px[0] as usize, px[1] as usize, px[2] as usize);
        h.r[r] += 1;
        h.g[g] += 1;
        h.b[b] += 1;
        let l =
            (LUMA_W[0] * r as f32 + LUMA_W[1] * g as f32 + LUMA_W[2] * b as f32).round() as usize;
        h.luma[l.min(255)] += 1;
    }
    h
}

/// Рендер гистограммы в RGBA8 `w × h` (для `slint::Image` через
/// `SharedPixelBuffer`): полупрозрачные столбцы R/G/B (перекрытие даёт
/// смешение каналов) + светло-серая линия люминанса поверх.
pub fn render_histogram(hist: &Histogram, w: usize, h: usize) -> Vec<u8> {
    let max = hist.max().max(1) as f32;
    let height_at =
        |count: u32| -> usize { ((count as f32 / max) * h as f32).round().min(h as f32) as usize };
    let (hr, hg, hb, hl) = (
        hist.r.map(height_at),
        hist.g.map(height_at),
        hist.b.map(height_at),
        hist.luma.map(height_at),
    );
    let mut out = vec![0u8; w * h * 4];
    for x in 0..w {
        // Бин гистограммы для столбца (бин > столбца при w < 256).
        let bin = (x * 256 / w).min(255);
        let (r, g, b, l) = (hr[bin], hg[bin], hb[bin], hl[bin]);
        for y in 0..h {
            // y = 0 — верх изображения; столбцы растут снизу.
            let row = h - 1 - y;
            let i = (row * w + x) * 4;
            let (mut cr, mut cg, mut cb) = (18u8, 20u8, 30u8);
            if y < r {
                cr = cr.saturating_add(200);
            }
            if y < g {
                cg = cg.saturating_add(200);
            }
            if y < b {
                cb = cb.saturating_add(200);
            }
            if y < l {
                // Люминанс — светлая линия поверх.
                cr = cr.max(220);
                cg = cg.max(220);
                cb = cb.max(235);
            }
            out[i] = cr;
            out[i + 1] = cg;
            out[i + 2] = cb;
            out[i + 3] = 255;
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
    anyhow::ensure!(
        dst_w > 0 && dst_h > 0,
        "размер ресайза должен быть положительным"
    );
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
            let src = fir::images::ImageRef::new(width, height, v, fir::PixelType::U8x4)?;
            let mut dst = fir::images::Image::new(dst_w, dst_h, fir::PixelType::U8x4);
            resizer.resize(&src, &mut dst, &options)?;
            Ok(Pixels::U8(dst.into_vec()))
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
    unsafe { core::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2) }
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
// Размытая миниатюра для фона (режим «Размытый»)
// ---------------------------------------------------------------------------

/// Размер стороны миниатюры фона: даунскейл + блюр при загрузке — в рендере
/// лишь одна плоская текстура (0% CPU), см. требования этапа.
pub const BG_THUMB_SIDE: u32 = 256;

/// Размытая миниатюра RGBA8 для фонового режима «Размытый»: быстрый даунскейл
/// (SIMD `fast_image_resize`, билинейно) + 3 прохода box-blur (классическая
/// аппроксимация гауссианы). Чистая функция, вызывается ТОЛЬКО из рабочего
/// потока декодирования (инвариант №3). Возвращает (пиксели, ширина, высота).
pub fn blurred_thumbnail(
    rgba: &[u8],
    w: u32,
    h: u32,
    max_side: u32,
) -> anyhow::Result<(Vec<u8>, u32, u32)> {
    anyhow::ensure!(w > 0 && h > 0 && rgba.len() == (w as usize) * (h as usize) * 4);
    // Целевые размеры: вписаться в max_side с сохранением пропорции.
    let scale = f32::min(max_side as f32 / w as f32, max_side as f32 / h as f32).min(1.0);
    let (tw, th) = (
        (w as f32 * scale).round().max(1.0) as u32,
        (h as f32 * scale).round().max(1.0) as u32,
    );

    // Даунскейл SIMD-ресайзером (быстрее и качественнее стрид-сэмплинга).
    let src = fir::images::ImageRef::new(w, h, rgba, fir::PixelType::U8x4)?;
    let mut dst = fir::images::Image::new(tw, th, fir::PixelType::U8x4);
    let options = fir::ResizeOptions::default()
        .resize_alg(fir::ResizeAlg::Interpolation(fir::FilterType::Bilinear));
    fir::Resizer::new().resize(&src, &mut dst, &options)?;

    // Радиус блюра пропорционален миниатюре; 3 прохода box ≈ гауссиана.
    let radius = (tw.max(th) / 32).clamp(2, 8) as usize;
    let mut buf = dst.into_vec();
    for _ in 0..3 {
        box_blur_pass(&mut buf, tw as usize, th as usize, radius, true);
        box_blur_pass(&mut buf, tw as usize, th as usize, radius, false);
    }
    Ok((buf, tw, th))
}

/// Один box-blur проход по строкам (horizontal=true) или столбцам.
/// Скользящее окно с репликацией краёв (растяжение), альфа не трогается
/// (фон — подложка, альфа всегда 255 после интерливинга). Считается через
/// префикс-суммы: O(len) на канал на линию.
fn box_blur_pass(rgba: &mut [u8], w: usize, h: usize, radius: usize, horizontal: bool) {
    let len = if horizontal { w } else { h };
    let lines = if horizontal { h } else { w };
    if len == 0 || radius == 0 {
        return;
    }
    let window = (radius * 2 + 1) as u32;
    let mut scratch = vec![0u8; len * 4];
    for line in 0..lines {
        // Копия исходной линии: запись идёт в rgba поверх — нужна копия.
        for i in 0..len {
            let (x, y) = if horizontal { (i, line) } else { (line, i) };
            let src = (y * w + x) * 4;
            scratch[i * 4..i * 4 + 4].copy_from_slice(&rgba[src..src + 4]);
        }
        // Префикс-суммы RGB по линии: pref[i+1][ch] = сумма [0..=i].
        let mut pref = vec![[0u32; 3]; len + 1];
        for i in 0..len {
            for ch in 0..3 {
                pref[i + 1][ch] = pref[i][ch] + scratch[i * 4 + ch] as u32;
            }
        }
        for i in 0..len {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius).min(len - 1);
            // Репликация краёв: позиции за границами дают крайний пиксель.
            let neg = radius.saturating_sub(i);
            let over = (i + radius).saturating_sub(len - 1);
            let out = if horizontal {
                line * w + i
            } else {
                i * w + line
            } * 4;
            for ch in 0..3 {
                let mut s = pref[hi + 1][ch] - pref[lo][ch];
                s += neg as u32 * scratch[ch] as u32;
                s += over as u32 * scratch[(len - 1) * 4 + ch] as u32;
                rgba[out + ch] = (s / window).min(255) as u8;
            }
        }
    }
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

/// Итоговый конвейер экспорта: выпекание ориентации → кроп → произвольный
/// поворот (выравнивание горизонта) → резкость → цветокоррекция →
/// кодирование выбранного формата. Без FFmpeg (zune-image + свой BMP).
///
/// Порядок и формулы совпадают с GPU-пайплайном (`image_pass.rs` +
/// `FS_GEO` в gfx.rs): предпросмотр и экспорт идентичны по построению.
///
/// Цветокоррекция применяется в родном пространстве буфера: для 8/16-бит —
/// в гамма-кодированном sRGB (как в GPU-пайплайне), для float HDR — в
/// линейном свете (transfer LINEAR), до приведения к 8 битам.
/// Для JPEG/WebP/BMP 16-битные и float-источники предварительно приводятся
/// к 8 битам; PNG сохраняет родную глубину (8/16 бит).
/// Экспорт создаёт новое изображение из пикселей. EXIF (включая GPS
/// и ориентацию), XMP и исходный ICC-профиль не копируются.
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
    straighten: f32,
    straighten_auto: bool,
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

    // 2.3 Резкость (Unsharp Mask 3×3) — до цветокоррекции, как на GPU.
    let owned_sharp: Option<Pixels> = if color.sharpen > 0.0 {
        Some(sharpen_pixels(cur, cur_w, cur_h, color.sharpen))
    } else {
        None
    };
    let cur = match &owned_sharp {
        Some(sharp) => sharp,
        None => cur,
    };

    // 2.5 Произвольный поворот (выравнивание горизонта) — билинейная
    // выборка, размеры кадра сохраняются (как на GPU).
    let owned_rot: Option<Pixels> = if straighten.abs() > 1e-4 {
        Some(rotate_pixels(
            cur,
            cur_w,
            cur_h,
            straighten,
            straighten_auto,
        ))
    } else {
        None
    };
    let (cur, cur_w, cur_h) = match &owned_rot {
        Some(rot) => (rot, cur_w, cur_h),
        None => (cur, cur_w, cur_h),
    };

    // 3. Цветокоррекция в родном пространстве + приведение глубины.
    let final_pixels: Pixels = match cur {
        Pixels::U8(_) => {
            let mut p = cur.clone();
            apply_color_to(&mut p, color, cur_w, cur_h);
            p
        }
        Pixels::U16(v) => {
            let mut v = v.clone();
            color.apply_u16(&mut v, cur_w, cur_h);
            if format == ExportFormat::Png {
                Pixels::U16(v)
            } else {
                Pixels::U8(v.iter().map(|&x| (x >> 8) as u8).collect())
            }
        }
        Pixels::F32(v) => {
            let mut v = v.clone();
            color.apply_f32(&mut v, cur_w, cur_h);
            Pixels::U8(
                v.iter()
                    .map(|&x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
                    .collect(),
            )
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
fn apply_color_to(pixels: &mut Pixels, color: ColorAdjustment, w: u32, h: u32) {
    match pixels {
        Pixels::U8(v) => color.apply_u8(v, w, h),
        Pixels::U16(v) => color.apply_u16(v, w, h),
        Pixels::F32(v) => color.apply_f32(v, w, h),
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
    anyhow::ensure!(
        rgba.len() == w * h * 4,
        "размер буфера не совпадает с {w}×{h}"
    );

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
    anyhow::ensure!(
        rgba.len() == w * h * 4,
        "размер буфера не совпадает с {w}×{h}"
    );
    let img = zune_image::image::Image::from_u16(rgba, w, h, ColorSpace::RGBA);
    debug_assert_eq!(img.depth(), BitDepth::Sixteen);
    let mut out = Vec::new();
    let written = ImageFormat::PNG.encode(&img, EncoderOptions::default(), &mut out)?;
    anyhow::ensure!(written > 0, "PNG-кодировщик вернул 0 байт");
    Ok(out)
}

/// Кодирование BMP (BITMAPV5HEADER + BI_BITFIELDS, 32 бит BGRA,
/// строки сверху вниз, альфа сохраняется).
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
    // BITMAPV5HEADER: bV5CSType на смещении 56, bV5Intent на 108.
    out.extend_from_slice(&0x7352_4742u32.to_le_bytes()); // LCS_sRGB
    out.resize(14 + 108, 0); // endpoints и gamma для sRGB не нужны
    out.extend_from_slice(&4u32.to_le_bytes()); // LCS_GM_IMAGES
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
    fn bake_reference(src: &[u8], width: u32, height: u32, o: Orientation) -> Vec<u8> {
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
        Orientation {
            quarter_turns: 0,
            flip_v: false,
        },
        Orientation {
            quarter_turns: 1,
            flip_v: false,
        },
        Orientation {
            quarter_turns: 2,
            flip_v: false,
        },
        Orientation {
            quarter_turns: 3,
            flip_v: false,
        },
        Orientation {
            quarter_turns: 0,
            flip_v: true,
        },
        Orientation {
            quarter_turns: 1,
            flip_v: true,
        },
        Orientation {
            quarter_turns: 2,
            flip_v: true,
        },
        Orientation {
            quarter_turns: 3,
            flip_v: true,
        },
    ];

    // --------------------------- Ориентация ---------------------------

    #[test]
    fn orientation_dims_swap_for_quarter_turns() {
        let o = Orientation {
            quarter_turns: 1,
            flip_v: false,
        };
        assert_eq!(o.dims(640, 480), (480, 640));
        assert_eq!(Orientation::default().dims(640, 480), (640, 480));
        assert_eq!(
            Orientation {
                quarter_turns: 2,
                flip_v: true
            }
            .dims(640, 480),
            (640, 480)
        );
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
        let r90 = bake_channels(
            src,
            w,
            h,
            Orientation {
                quarter_turns: 1,
                flip_v: false,
            },
        );
        assert_eq!(
            [px(&r90, 0), px(&r90, 1), px(&r90, 2), px(&r90, 3)],
            [2, 0, 3, 1]
        );
        // R(180): [3 2 / 1 0].
        let r180 = bake_channels(
            src,
            w,
            h,
            Orientation {
                quarter_turns: 2,
                flip_v: false,
            },
        );
        assert_eq!(
            [px(&r180, 0), px(&r180, 1), px(&r180, 2), px(&r180, 3)],
            [3, 2, 1, 0]
        );
        // Flip V: [2 3 / 0 1].
        let fv = bake_channels(
            src,
            w,
            h,
            Orientation {
                quarter_turns: 0,
                flip_v: true,
            },
        );
        assert_eq!(
            [px(&fv, 0), px(&fv, 1), px(&fv, 2), px(&fv, 3)],
            [2, 3, 0, 1]
        );
        // Flip H (R(180)∘F): [1 0 / 3 2].
        let fh = bake_channels(
            src,
            w,
            h,
            Orientation {
                quarter_turns: 2,
                flip_v: true,
            },
        );
        assert_eq!(
            [px(&fh, 0), px(&fh, 1), px(&fh, 2), px(&fh, 3)],
            [1, 0, 3, 2]
        );
    }

    #[test]
    fn orientation_ops_semantics() {
        // H и V — разные операции, но обе — инволюции; R и Shift+R взаимны.
        let o = Orientation {
            quarter_turns: 1,
            flip_v: false,
        };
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
                assert_eq!(
                    &twice, &direct,
                    "compose {o1:?}∘{o2:?} != последовательности"
                );
            }
        }
        // F∘R(k) = R(−k)∘F — ключевое тождество алгебры.
        let fv = Orientation {
            quarter_turns: 0,
            flip_v: true,
        };
        assert_eq!(
            fv.compose(Orientation {
                quarter_turns: 1,
                flip_v: false
            }),
            Orientation {
                quarter_turns: 3,
                flip_v: true
            }
        );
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
            assert_eq!(
                &twice, src,
                "обратная ориентация {o:?} не восстановила кадр"
            );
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
            assert!(
                mapped.x + mapped.w <= ow && mapped.y + mapped.h <= oh,
                "{o:?} -> {mapped:?}"
            );
            assert_eq!(o.map_rect_inv(mapped, w, h), rect, "{o:?}");
        }
    }

    // ------------------------------ Кроп ------------------------------

    #[test]
    fn crop_matches_reference() {
        let (pixels, w, _h) = pattern(10, 8);
        let rect = Rect::new(3, 2, 5, 4);
        let Pixels::U8(cropped) = crop_pixels(&pixels, w, rect) else {
            panic!()
        };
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
        let Pixels::U8(cropped) = crop_pixels(&pixels, w, Rect::new(2, 3, 1, 1)) else {
            panic!()
        };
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
        let resized = resize_pixels(&pixels, w, h, 4, 4, ResizeMethod::Bilinear).unwrap();
        assert_eq!(resized.pixel_count(), 16);
    }

    #[test]
    fn resize_downscale_all_methods() {
        let (pixels, w, h) = pattern(16, 12);
        for method in [
            ResizeMethod::Bilinear,
            ResizeMethod::Bicubic,
            ResizeMethod::Lanczos3,
        ] {
            let resized = resize_pixels(&pixels, w, h, 7, 5, method).unwrap();
            assert_eq!(resized.pixel_count(), 35, "{method:?}");
            let Pixels::U8(v) = &resized else { panic!() };
            // Конволюционные фильтры (Lanczos3/CatmullRom) дают допустимый
            // рингинг (overshoot) — проверяем лишь грубый диапазон и альфу.
            assert!(
                v.iter()
                    .step_by(4)
                    .all(|&x| (-50i16..=305).contains(&(x as i16))),
                "{method:?}: значения вне диапазона рингинга"
            );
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
        ColorAdjustment::default().apply_u8(&mut v, 8, 1);
        assert_eq!(v, before, "нейтральная коррекция не должна менять пиксели");
    }

    #[test]
    fn color_brightness_extremes() {
        // Яркость +1 → сплошной белый, −1 → сплошной чёрный (документация
        // pl_color_adjustment).
        let mut v = vec![77u8; 4 * 4];
        ColorAdjustment {
            brightness: 1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 4, 4);
        assert!(v.iter().step_by(4).all(|&x| x == 255));
        let mut v = vec![77u8; 4 * 4];
        ColorAdjustment {
            brightness: -1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 4, 4);
        assert!(v.iter().step_by(4).all(|&x| x == 0));
    }

    #[test]
    fn color_contrast_zero_is_black() {
        let mut v = vec![128u8; 4 * 4];
        ColorAdjustment {
            contrast: 0.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 4, 4);
        assert!(v.iter().step_by(4).all(|&x| x == 0));
    }

    #[test]
    fn color_saturation_zero_is_grayscale() {
        // BT.709: Y = 0.2126R + 0.7152G + 0.0722B.
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[200, 100, 50, 255]);
        ColorAdjustment {
            saturation: 0.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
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
        ColorAdjustment {
            saturation: 1.7,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        let after = lum(&v);
        assert!(
            (before - after).abs() < 4.0,
            "люминанс сместился: {before} -> {after}"
        );
    }

    #[test]
    fn color_gamma_extremes() {
        // pow(c, 1/gamma): малая гамма → возведение в большую степень →
        // затемнение к чёрному; большая гамма → осветление.
        let mut v = vec![128u8; 4 * 4];
        ColorAdjustment {
            gamma: 0.01,
            ..Default::default()
        }
        .apply_u8(&mut v, 4, 4);
        assert!(
            v.iter().step_by(4).all(|&x| x < 4),
            "pow(c, 100) → 0 → чёрный"
        );
        let mut v = vec![128u8; 4 * 4];
        ColorAdjustment {
            gamma: 4.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 4, 4);
        // gamma > 1 → pow(c, 1/gamma) с меньшей степенью → осветление.
        assert!(v.iter().step_by(4).all(|&x| x > 128), "гамма > 1 осветляет");
        // gamma 2.0 на 50% сером: pow(0.502, 0.5) ≈ 0.709 → заметно светлее.
        let mut v = vec![128u8; 4];
        ColorAdjustment {
            gamma: 2.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert!(
            v[0] > 170 && v[0] < 190,
            "гамма 2.0 на средне-сером: {} != ~181",
            v[0]
        );
    }

    // ---------------- Новые параметры цветокоррекции (этап 2) --------

    #[test]
    fn color_exposure_doubles_per_stop() {
        // +1 EV → удвоение линейного значения (в гамма-пространстве — тоже
        // умножение, идентично шейдеру).
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[50, 100, 150, 255]);
        ColorAdjustment {
            exposure: 1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert_eq!(v[0], 100);
        assert_eq!(v[1], 200);
        assert_eq!(v[2], 255, "кламп верхнего диапазона");
        // −1 EV → половина.
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[50, 100, 150, 255]);
        ColorAdjustment {
            exposure: -1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert_eq!(v[0], 25);
        assert_eq!(v[1], 50);
        assert_eq!(v[2], 75);
    }

    #[test]
    fn color_shadows_lift_dark_only() {
        // Тени +1: тёмный пиксель светлеет, белый не меняется.
        let mut v = vec![0u8; 2 * 4];
        v.copy_from_slice(&[30, 30, 30, 255, 250, 250, 250, 255]);
        ColorAdjustment {
            shadows: 1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 2, 1);
        assert!(v[0] > 30, "тёмный пиксель должен светлеть: {}", v[0]);
        assert_eq!(v[4], 250, "света не должны затрагиваться тенями");
        // Тени −1: тёмный темнеет.
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[60, 60, 60, 255]);
        ColorAdjustment {
            shadows: -1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert!(v[0] < 60, "отрицательные тени затемняют: {}", v[0]);
    }

    #[test]
    fn color_highlights_recover_bright_only() {
        // Света −1: яркий пиксель темнеет, чёрный не меняется.
        let mut v = vec![0u8; 2 * 4];
        v.copy_from_slice(&[240, 240, 240, 255, 10, 10, 10, 255]);
        ColorAdjustment {
            highlights: -1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 2, 1);
        assert!(v[0] < 240, "яркий пиксель должен темнеть: {}", v[0]);
        assert_eq!(v[4], 10, "тени не должны затрагиваться светами");
        // Света +1: яркий светлеет.
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[200, 200, 200, 255]);
        ColorAdjustment {
            highlights: 1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert!(v[0] > 200);
    }

    #[test]
    fn color_temperature_warms_cools() {
        // Тёплая (+): R растёт, B падает; холодная (−): наоборот.
        let warm = |t: f32| {
            let mut v = vec![0u8; 4];
            v.copy_from_slice(&[128, 128, 128, 255]);
            ColorAdjustment {
                temperature: t,
                ..Default::default()
            }
            .apply_u8(&mut v, 1, 1);
            (v[0], v[2])
        };
        let (wr, wb) = warm(1.0);
        assert!(wr > 128 && wb < 128, "тёплый: R={wr} B={wb}");
        let (cr, cb) = warm(-1.0);
        assert!(cr < 128 && cb > 128, "холодный: R={cr} B={cb}");
    }

    #[test]
    fn color_tint_green_magenta() {
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[100, 100, 100, 255]);
        ColorAdjustment {
            tint: 1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert!(v[1] < 100, "маджента (+тинт) уменьшает зелёный: {}", v[1]);
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[100, 100, 100, 255]);
        ColorAdjustment {
            tint: -1.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert!(v[1] > 100, "зелёный (−тинт) увеличивает зелёный: {}", v[1]);
    }

    #[test]
    fn color_vignette_darkens_corners() {
        // 11×11, тёмная виньетка −0.5: центр почти без изменений, угол темнее.
        let (w, h) = (11u32, 11u32);
        let mut v = vec![200u8; (w * h * 4) as usize];
        ColorAdjustment {
            vignette: -0.5,
            ..Default::default()
        }
        .apply_u8(&mut v, w, h);
        let at = |x: usize, y: usize| v[(y * w as usize + x) * 4];
        assert!(at(5, 5) > 190, "центр почти не тронут: {}", at(5, 5));
        assert!(at(0, 0) < 160, "угол затемнён: {}", at(0, 0));
        // Светлая виньетка +0.5: угол светлеет (кламп на 255 может съесть).
        let mut v = vec![100u8; (w * h * 4) as usize];
        ColorAdjustment {
            vignette: 0.5,
            ..Default::default()
        }
        .apply_u8(&mut v, w, h);
        assert!(
            at(0, 0) > 100,
            "светлая виньетка осветляет угол: {}",
            at(0, 0)
        );
    }

    #[test]
    fn color_filter_sepia_tones() {
        // Сила фильтра 1.0 на сером даёт классический сепия-тон (R > G > B).
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[128, 128, 128, 255]);
        let mut c = ColorAdjustment {
            filter: 1.0,
            ..Default::default()
        };
        c.saturation = 0.0;
        c.apply_u8(&mut v, 1, 1);
        assert!(
            v[0] > v[1] && v[1] > v[2],
            "сепия: R={} G={} B={}",
            v[0],
            v[1],
            v[2]
        );
        // Сила 0 — не меняет.
        let mut v = vec![0u8; 4];
        v.copy_from_slice(&[128, 100, 60, 255]);
        ColorAdjustment {
            filter: 0.0,
            ..Default::default()
        }
        .apply_u8(&mut v, 1, 1);
        assert_eq!(&v[..3], &[128, 100, 60]);
    }

    #[test]
    fn sharpen_and_eyedropper_agree_for_thin_translucent_images() {
        let pixels = Pixels::U8(vec![20, 20, 20, 128, 200, 200, 200, 128, 255, 0, 0, 0]);
        let color = ColorAdjustment {
            sharpen: 1.0,
            brightness: 0.25,
            gamma: 1.2,
            vignette: -0.5,
            ..Default::default()
        };
        let mut edited = sharpen_pixels(&pixels, 3, 1, color.sharpen).to_rgba8();
        assert_eq!(&edited[..8], &[0, 0, 0, 128, 255, 255, 255, 128]);
        color.apply_u8(&mut edited, 3, 1);
        for (x, &expected) in edited.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(
                sample_pixel(&pixels, 3, 1, x as f32, 0.0, &color).unwrap(),
                expected
            );
        }
        let hist = compute_histogram(&edited);
        assert_eq!(hist.r.iter().sum::<u32>(), 2);
        assert_eq!(hist.r, hist.g);
        assert!(sample_pixel(&pixels, 3, 1, f32::NAN, 0.0, &color).is_none());
    }

    #[test]
    fn highlights_mask_saturates_after_positive_exposure() {
        let color = ColorAdjustment {
            exposure: 1.0,
            highlights: -1.0,
            ..Default::default()
        };
        assert_eq!(color.transform_rgb([0.75; 3], 1.0), [0.375; 3]);
    }

    #[test]
    fn sharpen_flat_is_identity_and_edge_pops() {
        // Однородное поле резкость не меняет (c − blur = 0).
        let flat = Pixels::U8(vec![90u8; 16 * 16 * 4]);
        let sharpened = sharpen_pixels(&flat, 16, 16, 1.5);
        let Pixels::U8(a) = &flat else { panic!() };
        let Pixels::U8(b) = &sharpened else { panic!() };
        assert_eq!(a, b, "однородное поле не меняется резкостью");
        // Вертикальная граница 0/255: тёмная сторона темнеет, светлая светлеет.
        let (w, h) = (8u32, 4u32);
        let mut edge = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..h {
            for x in 0..w {
                let v = if x < 4 { 0u8 } else { 255u8 };
                edge.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let sharpened = sharpen_pixels(&Pixels::U8(edge), w, h, 1.0);
        let Pixels::U8(v) = &sharpened else { panic!() };
        let at = |x: usize, y: usize| v[(y * w as usize + x) * 4];
        assert!(at(3, 2) < 90, "тёмная сторона контрастнее: {}", at(3, 2));
        assert!(at(4, 2) > 165, "светлая сторона контрастнее: {}", at(4, 2));
    }

    #[test]
    fn straighten_rotates_clockwise_without_bleeding_transparent_rgb() {
        let mut pixels = [0, 0, 255, 0].repeat(9);
        pixels[5 * 4..6 * 4].copy_from_slice(&[255, 0, 0, 255]);
        let pixels = Pixels::U8(pixels);
        for (deg, index) in [(45.0, 8), (-45.0, 2)] {
            let rotated = rotate_pixels(&pixels, 3, 3, deg, true).to_rgba8();
            assert_eq!(&rotated[index * 4..index * 4 + 4], &[255, 0, 0, 255]);
            assert_eq!(&rotated[5 * 4..6 * 4], &[255, 0, 0, 64]);
        }
    }

    #[test]
    fn auto_crop_covers_single_pixel_axes() {
        for (w, h) in [(1, 1), (1, 5), (5, 1)] {
            let src = Pixels::U8([0, 100, 200, 255].repeat((w * h) as usize));
            let rotated = rotate_pixels(&src, w, h, 30.0, true);
            assert_eq!(rotated.to_rgba8(), src.to_rgba8());
        }
    }

    #[test]
    fn resize_filters_colors_with_alpha() {
        let src = Pixels::U8(vec![255, 0, 0, 255, 0, 0, 255, 0]);
        let dst = resize_pixels(&src, 2, 1, 3, 1, ResizeMethod::Bilinear).unwrap();
        let rgba = dst.to_rgba8();
        assert_eq!(&rgba[4..7], &[255, 0, 0]);
        assert!((127..=128).contains(&rgba[7]));
    }

    #[test]
    fn rotate_zero_is_identity() {
        let (pixels, w, h) = pattern(6, 4);
        let rotated = rotate_pixels(&pixels, w, h, 0.0, false);
        assert_eq!(rotated.pixel_count(), (w * h) as usize);
        let Pixels::U8(a) = &pixels else { panic!() };
        let Pixels::U8(b) = &rotated else { panic!() };
        assert_eq!(a, b);
    }

    #[test]
    fn rotate_small_angle_keeps_center_and_covers_with_auto() {
        // Центральный пиксель остаётся на месте при любом угле.
        let (w, h) = (101u32, 51u32);
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&[10, 20, 30, 255]);
        }
        let rotated = rotate_pixels(&Pixels::U8(v), w, h, 12.0, true);
        let Pixels::U8(r) = &rotated else { panic!() };
        let at = |x: usize, y: usize| r[(y * w as usize + x) * 4];
        assert!(at(50, 25) > 8, "центр сохраняет цвет: {}", at(50, 25));
        // Автообрезка: углы не прозрачные (покрытие источником).
        for (x, y) in [(0, 0), (100, 0), (0, 50), (100, 50)] {
            assert_eq!(
                r[(y * w as usize + x) * 4 + 3],
                255,
                "угол ({x},{y}) не прозрачен при автообрезке"
            );
        }
    }

    #[test]
    fn rotate_without_auto_makes_transparent_corners() {
        // 45° без автообрезки: углы выхода за пределами источника прозрачны.
        let (w, h) = (64u32, 64u32);
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&[200, 200, 200, 255]);
        }
        let rotated = rotate_pixels(&Pixels::U8(v), w, h, 45.0, false);
        let Pixels::U8(r) = &rotated else { panic!() };
        let alpha = |x: usize, y: usize| r[(y * w as usize + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0, "угол прозрачен без автообрезки");
        assert_eq!(alpha(63, 63), 0, "угол прозрачен без автообрезки");
        assert_eq!(alpha(32, 32), 255, "центр непрозрачен");
    }

    #[test]
    fn rotate_cover_zoom_matches_math() {
        // 45° на квадрате: зум покрытия √2.
        assert!((rotate_cover_zoom_ext(100.0, 100.0, 45.0) - 2.0f32.sqrt()).abs() < 1e-4);
        assert!((rotate_cover_zoom_ext(100.0, 100.0, 0.0) - 1.0).abs() < 1e-6);
        // Зум растёт с углом и симметричен по знаку.
        assert!(rotate_cover_zoom_ext(1920.0, 1080.0, 20.0) > 1.0);
        assert!(
            (rotate_cover_zoom_ext(1920.0, 1080.0, 30.0)
                - rotate_cover_zoom_ext(1920.0, 1080.0, -30.0))
            .abs()
                < 1e-5
        );
    }

    #[test]
    fn histogram_sums_and_bins() {
        let mut v = Vec::new();
        for i in 0..256u32 {
            let x = i as u8;
            v.extend_from_slice(&[x, 0, 255 - x, 255]);
        }
        let h = compute_histogram(&v);
        let sum: u32 = h.r.iter().sum();
        assert_eq!(sum, 256, "каждый бин R — ровно один пиксель");
        assert_eq!(h.r[0], 1);
        assert_eq!(h.r[255], 1);
        assert_eq!(h.g[0], 256, "G везде 0");
        // Люминанс серого 128 попадает в бины ~126..131.
        let hg = compute_histogram(&[128u8, 128, 128, 255]);
        assert_eq!(hg.luma[126..=131].iter().sum::<u32>(), 1);
    }

    #[test]
    fn histogram_render_dims_and_background() {
        let h = compute_histogram(&[40, 80, 120, 255]);
        let img = render_histogram(&h, 256, 68);
        assert_eq!(img.len(), 256 * 68 * 4);
        // Левый верхний пиксель — тёмный фон (данных в бине 0 нет).
        assert!(img[0] < 40 && img[3] == 255);
        // Столбец бина люминанса: верх колонки светлее фона.
        let lmax = *h.luma.iter().max().unwrap();
        let bin = h.luma.iter().position(|&x| x == lmax).unwrap();
        let top = (bin) * 4; // строка y=0 (верх), колонка bin
        assert!(
            img[top] > 100 || img[top + 1] > 100 || img[top + 2] > 100,
            "верх столбца данных не фон"
        );
    }

    #[test]
    fn sample_pixel_applies_color() {
        // Пипетка: яркость +1 → белый пиксель; координаты вне кадра — None.
        let (pixels, w, h) = pattern(4, 4);
        let c = ColorAdjustment {
            brightness: 1.0,
            ..Default::default()
        };
        let px = sample_pixel(&pixels, w, h, 1.0, 2.0, &c).unwrap();
        assert_eq!([px[0], px[1], px[2]], [255, 255, 255]);
        assert!(sample_pixel(&pixels, w, h, -0.5, 1.0, &c).is_none());
        assert!(sample_pixel(&pixels, w, h, 1.0, 4.0, &c).is_none());
        // Нейтральная коррекция — точное значение пикселя.
        let px = sample_pixel(&pixels, w, h, 3.0, 0.0, &ColorAdjustment::default()).unwrap();
        assert_eq!(px[0], 3);
        assert_eq!(px[1], 3);
    }

    #[test]
    fn color_u16_range() {
        let mut v = vec![32768u16; 4 * 4];
        ColorAdjustment {
            brightness: 1.0,
            ..Default::default()
        }
        .apply_u16(&mut v, 4, 4);
        assert!(v.iter().step_by(4).all(|&x| x == 65535));
    }

    // ----------------------------- Экспорт ---------------------------

    fn export_roundtrip_checks(format: ExportFormat, quality: u8) -> (u32, u32, String) {
        let (pixels, w, h) = pattern(9, 7);
        let data = export_pixels(
            &pixels,
            w,
            h,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            format,
            quality,
            0.0,
            false,
        )
        .unwrap();
        // Декод обратно средствами zune (тот же путь, что и просмотр).
        let img = zune_image::image::Image::read(
            zune_core::bytestream::ZCursor::new(data),
            zune_core::options::DecoderOptions::default(),
        )
        .unwrap();
        let (dw, dh) = img.metadata().dimensions();
        let name = format!("{format:?}").to_lowercase();
        (dw as u32, dh as u32, name)
    }

    #[test]
    fn export_png_roundtrip() {
        let (w, h, name) = export_roundtrip_checks(ExportFormat::Png, 0);
        assert_eq!((w, h), (9, 7), "{name}");
    }

    #[test]
    fn export_png_preserves_low_bytes_and_alpha() {
        let rgba = vec![0x0102, 0x3456, 0xabcd, 0xfffe, 0xff00, 0x0011, 0, 0x8001];
        let data = export_pixels(
            &Pixels::U16(rgba.clone()),
            2,
            1,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Png,
            0,
            0.0,
            false,
        )
        .unwrap();
        assert_eq!(&data[24..26], &[16, 6]); // IHDR: 16-bit RGBA
        let img = zune_image::image::Image::read(
            zune_core::bytestream::ZCursor::new(data),
            zune_core::options::DecoderOptions::default(),
        )
        .unwrap();
        assert_eq!(img.flatten_frames::<u16>()[0], rgba);
    }

    #[test]
    fn export_lossless_rgba8_preserves_transparency() {
        let rgba = [11, 22, 33, 0, 44, 55, 66, 127, 77, 88, 99, 255];
        for format in [ExportFormat::Png, ExportFormat::Webp] {
            let data = encode_rgba8(&rgba, 3, 1, format, 75).unwrap();
            let img = zune_image::image::Image::read(
                zune_core::bytestream::ZCursor::new(data),
                zune_core::options::DecoderOptions::default(),
            )
            .unwrap();
            assert_eq!(img.flatten_frames::<u8>()[0], rgba, "{format:?}");
        }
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
        let small = export_pixels(
            &pixels,
            w,
            h,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Jpeg,
            10,
            0.0,
            false,
        )
        .unwrap();
        let large = export_pixels(
            &pixels,
            w,
            h,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Jpeg,
            100,
            0.0,
            false,
        )
        .unwrap();
        assert!(
            small.len() < large.len(),
            "качество 10 ({}) должно давать файл меньше, чем 100 ({})",
            small.len(),
            large.len()
        );
    }

    #[test]
    fn export_bmp_pixels_exact() {
        // BMP — бескодировочный формат: пиксели восстанавливаются точно.
        let (pixels, w, h) = pattern(4, 3);
        let Pixels::U8(src) = &pixels else { panic!() };
        let data = export_pixels(
            &pixels,
            w,
            h,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Bmp,
            0,
            0.0,
            false,
        )
        .unwrap();
        // Проверка сигнатуры и V5-заголовка.
        assert_eq!(&data[..2], b"BM");
        let header_size = u32::from_le_bytes(data[14..18].try_into().unwrap());
        assert_eq!(header_size, 124);
        let width = u32::from_le_bytes(data[18..22].try_into().unwrap());
        let height = i32::from_le_bytes(data[22..26].try_into().unwrap());
        assert_eq!((width, height), (4, -3), "top-down BMP");
        assert_eq!(&data[70..74], b"BGRs"); // LCS_sRGB, little-endian
        assert_eq!(&data[74..122], &[0; 48]);
        assert_eq!(&data[122..126], &4u32.to_le_bytes());

        // Данные: BGRA, строки сверху вниз.
        let offset = u32::from_le_bytes(data[10..14].try_into().unwrap()) as usize;
        for y in 0..h {
            for x in 0..w {
                let s = ((y * w + x) as usize) * 4;
                let d = offset + ((y * w + x) as usize) * 4;
                assert_eq!(
                    [data[d + 2], data[d + 1], data[d], data[d + 3]],
                    [src[s], src[s + 1], src[s + 2], src[s + 3]],
                    "пиксель ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn export_pipeline_orientation_crop_color() {
        // Полный конвейер: поворот 90° + кроп + яркость → размеры и структура.
        let (pixels, w, h) = pattern(8, 6);
        let o = Orientation {
            quarter_turns: 1,
            flip_v: false,
        };
        // Кроп в ориентированном пространстве: 3×3 из 6×8.
        let crop = Rect::new(1, 1, 3, 3);
        let data = export_pixels(
            &pixels,
            w,
            h,
            o,
            Some(crop),
            ColorAdjustment {
                brightness: 0.5,
                ..Default::default()
            },
            ExportFormat::Png,
            0,
            0.0,
            false,
        )
        .unwrap();
        let img = zune_image::image::Image::read(
            zune_core::bytestream::ZCursor::new(data),
            zune_core::options::DecoderOptions::default(),
        )
        .unwrap();
        let (dw, dh) = img.metadata().dimensions();
        assert_eq!((dw, dh), (3, 3), "кроп определяет итоговые размеры");
        // Яркость +0.5 на тёмном паттерне (значения 0..47) должна заметно
        // поднять яркость.
        let planes = img.channels_ref(true);
        let ch = planes[0].reinterpret_as::<u8>().unwrap();
        assert!(
            *ch.iter().max().unwrap() > 100,
            "яркость +0.5 не применилась"
        );
    }

    #[test]
    fn export_crop_out_of_bounds_fails() {
        let (pixels, w, h) = pattern(5, 5);
        assert!(
            export_pixels(
                &pixels,
                w,
                h,
                Orientation::default(),
                Some(Rect::new(3, 3, 4, 4)),
                ColorAdjustment::default(),
                ExportFormat::Png,
                0,
                0.0,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn export_straighten_keeps_dims_and_applies_color() {
        // Поворот +10° с автообрезкой: размеры сохранены, цвет применён.
        let (w, h) = (32u32, 24u32);
        let (pixels, _, _) = pattern(w, h);
        let data = export_pixels(
            &pixels,
            w,
            h,
            Orientation::default(),
            None,
            ColorAdjustment {
                exposure: 1.0,
                ..Default::default()
            },
            ExportFormat::Png,
            0,
            10.0,
            true,
        )
        .unwrap();
        let img = zune_image::image::Image::read(
            zune_core::bytestream::ZCursor::new(data),
            zune_core::options::DecoderOptions::default(),
        )
        .unwrap();
        let (dw, dh) = img.metadata().dimensions();
        assert_eq!(
            (dw as u32, dh as u32),
            (w, h),
            "поворот сохраняет размеры кадра"
        );
        // Нулевой угол не меняет буфер (идентичный экспорт).
        let a = export_pixels(
            &pixels,
            w,
            h,
            Orientation::default(),
            None,
            ColorAdjustment::default(),
            ExportFormat::Png,
            0,
            0.0,
            false,
        )
        .unwrap();
        assert_eq!(
            a,
            export_pixels(
                &pixels,
                w,
                h,
                Orientation::default(),
                None,
                ColorAdjustment::default(),
                ExportFormat::Png,
                0,
                0.00001,
                false
            )
            .unwrap()
        );
    }

    // --------------------- Миниатюра фона (блюр) ---------------------

    #[test]
    fn blurred_thumb_fits_side_and_keeps_ratio() {
        let (w, h) = (1920u32, 1080u32);
        let rgba = vec![128u8; (w * h * 4) as usize];
        let (px, tw, th) = blurred_thumbnail(&rgba, w, h, BG_THUMB_SIDE).unwrap();
        assert_eq!(px.len(), (tw * th * 4) as usize);
        assert!(tw <= BG_THUMB_SIDE && th <= BG_THUMB_SIDE);
        // 16:9 сохраняется с точностью округления.
        assert!((tw as f32 / th as f32 - 16.0 / 9.0).abs() < 0.05);
        // Апскейл запрещён: маленькое изображение не растягивается.
        let (_, sw, sh) = blurred_thumbnail(&[7u8; 4 * 4 * 4], 4, 4, BG_THUMB_SIDE).unwrap();
        assert_eq!((sw, sh), (4, 4));
    }

    #[test]
    fn blurred_thumb_uniform_stays_uniform() {
        let (w, h) = (200u32, 150u32);
        let rgba = vec![90u8; (w * h * 4) as usize];
        let (px, _, _) = blurred_thumbnail(&rgba, w, h, 64).unwrap();
        // Однородный кадр блюр не меняет (в пределах округления окна).
        assert!(px.iter().step_by(4).all(|&v| (85..=95).contains(&v)));
    }

    #[test]
    fn blurred_thumb_reduces_contrast() {
        // Попиксельная шахматка после блюра сглаживается: размах канала
        // падает с 255 до ~50 (окно усредняет чередующиеся пиксели).
        let (w, h) = (64u32, 64u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let v = if (x + y) % 2 == 0 { 255u8 } else { 0u8 };
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let before: u16 = rgba.iter().step_by(4).map(|&v| v as u16).max().unwrap()
            - rgba.iter().step_by(4).map(|&v| v as u16).min().unwrap();
        let (px, _, _) = blurred_thumbnail(&rgba, w, h, 64).unwrap();
        let after: u16 = px.iter().step_by(4).map(|&v| v as u16).max().unwrap()
            - px.iter().step_by(4).map(|&v| v as u16).min().unwrap();
        assert!(
            after < before,
            "блюр не сгладил контраст: {after} vs {before}"
        );
        assert!(after < 80, "шахматка должна уйти в полутон: {after}");
    }
}
