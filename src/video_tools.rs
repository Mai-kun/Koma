//! Состояние и математика видео-инструментов (неразрушающий стек правок).
//!
//! Чистая логика без FFI/GL: соотношение сторон, поворот/отражение, кроп
//! (нормированный прямоугольник + драг «start_rect + delta»), отображение
//! слайдеров цвета на [`ColorAdjustment`], планирование
//! перерисовки при скорости. Используется `video_pass.rs` (GPU-предпросмотр),
//! `snapshot` (экспорт кадра) и `main.rs` (UI/undo). Все функции покрыты
//! тестами — та же дисциплина, что у редактора изображений.

use crate::render::image_edit::ColorAdjustment;

// ---------------------------------------------------------------------------
// Соотношение сторон
// ---------------------------------------------------------------------------

/// Режим соотношения сторон отображения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AspectMode {
    /// Авто: по SAR/DAR источника.
    #[default]
    Auto,
    /// Растянуть в 16:9.
    W16H9,
    /// Растянуть в 4:3.
    W4H3,
    /// Растянуть в 21:9.
    W21H9,
    /// Квадрат 1:1.
    Square,
    /// Заполнить окно (cover: масштаб по большей стороне, излишки за краем).
    Fill,
}

impl AspectMode {
    pub fn from_index(i: i32) -> Self {
        match i.clamp(0, 5) {
            1 => Self::W16H9,
            2 => Self::W4H3,
            3 => Self::W21H9,
            4 => Self::Square,
            5 => Self::Fill,
            _ => Self::Auto,
        }
    }

    /// Индекс режима для UI (обратный к [`Self::from_index`]).
    pub fn index(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::W16H9 => 1,
            Self::W4H3 => 2,
            Self::W21H9 => 3,
            Self::Square => 4,
            Self::Fill => 5,
        }
    }

    fn ratio(self) -> Option<f32> {
        match self {
            Self::W16H9 => Some(16.0 / 9.0),
            Self::W4H3 => Some(4.0 / 3.0),
            Self::W21H9 => Some(21.0 / 9.0),
            Self::Square => Some(1.0),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Прямоугольники и кроп
// ---------------------------------------------------------------------------

/// Прямоугольник в окне/дисплее (пиксели, y вниз): позиция + размер.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }
}

/// Normalized edges. The draft uses display axes, VideoEdits uses source axes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl CropRect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }
}

/// Ручка кропа: 4 угла, 4 середины сторон, перенос рамки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropHandle {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Top,
    Bottom,
    Left,
    Right,
    Move,
}

/// Минимальный размер кропа (пикселей окна/кадра): рамка не может сжаться
/// в точку — ограничение схемы `start_rect + delta`.
pub const CROP_MIN_PX: f32 = 16.0;
/// Полухит-зона ручек (пикселей окна): клик в ±8px от угла/стороны.
pub const CROP_HIT_PX: f32 = 8.0;

/// Пресеты пропорций кропа (0 — свободный). Возвращают целевое w/h.
pub fn crop_ratio_preset(index: i32) -> Option<(f32, f32)> {
    match index {
        1 => Some((1.0, 1.0)),
        2 => Some((16.0, 9.0)),
        3 => Some((4.0, 3.0)),
        4 => Some((21.0, 9.0)),
        _ => None,
    }
}

/// Хит-тест рамки кропа в координатах окна. Приоритет: углы → стороны →
/// перенос (внутри рамки) → создание новой рамки (вне рамки — `None`,
/// вызывающий начинает выделение с точки).
pub fn crop_hit_test(px: f32, py: f32, rect: Rect) -> Option<CropHandle> {
    const H: f32 = CROP_HIT_PX;
    let near = |a: f32, b: f32| (a - b).abs() <= H;
    // Углы проверяются первыми: они перекрывают зоны сторон.
    if near(px, rect.x) && near(py, rect.y) {
        return Some(CropHandle::TopLeft);
    }
    if near(px, rect.right()) && near(py, rect.y) {
        return Some(CropHandle::TopRight);
    }
    if near(px, rect.x) && near(py, rect.bottom()) {
        return Some(CropHandle::BottomLeft);
    }
    if near(px, rect.right()) && near(py, rect.bottom()) {
        return Some(CropHandle::BottomRight);
    }
    let inside_x = px >= rect.x && px <= rect.right();
    let inside_y = py >= rect.y && py <= rect.bottom();
    if near(py, rect.y) && inside_x {
        return Some(CropHandle::Top);
    }
    if near(py, rect.bottom()) && inside_x {
        return Some(CropHandle::Bottom);
    }
    if near(px, rect.x) && inside_y {
        return Some(CropHandle::Left);
    }
    if near(px, rect.right()) && inside_y {
        return Some(CropHandle::Right);
    }
    if rect.contains(px, py) {
        return Some(CropHandle::Move);
    }
    None
}

/// Применить дельту драга к стартовой рамке (схема `start_rect + delta`).
///
/// `disp` — прямоугольник отображаемого кадра в окне (ограничение рамки);
/// `min_px` — минимальный размер рамки; `ratio` — пресет пропорций (w/h)
/// при активном пресете (для угловых/боковых ручек). Возвращает рамку в
/// координатах окна (x ≤ right, y ≤ bottom).
pub fn crop_apply_drag(
    handle: CropHandle,
    start: Rect,
    dx: f32,
    dy: f32,
    disp: Rect,
    min_px: f32,
    ratio: Option<(f32, f32)>,
) -> Rect {
    if disp.w <= 0.0 || disp.h <= 0.0 {
        return disp;
    }
    let min = min_px.max(1.0).min(disp.w).min(disp.h);
    // A window can shrink during a drag, or a fresh selection can
    // start within a handle's width of the right or bottom edge.
    let w = start.w.clamp(min, disp.w);
    let h = start.h.clamp(min, disp.h);
    let start = Rect::new(
        start.x.clamp(disp.x, (disp.right() - w).max(disp.x)),
        start.y.clamp(disp.y, (disp.bottom() - h).max(disp.y)),
        w,
        h,
    );
    // Прямоугольник «предлагаемый» драгом: меняются только стороны ручки.
    let (mut x0, mut y0, mut x1, mut y1) = (start.x, start.y, start.right(), start.bottom());
    // Ограничение дельт окном сразу: ручка не выходит за disp.
    let clamp = |v: f32, lo: f32, hi: f32| v.clamp(lo, hi.max(lo));
    match handle {
        CropHandle::TopLeft => {
            x0 = clamp(start.x + dx, disp.x, x1 - min);
            y0 = clamp(start.y + dy, disp.y, y1 - min);
        }
        CropHandle::TopRight => {
            x1 = clamp(start.right() + dx, x0 + min, disp.right());
            y0 = clamp(start.y + dy, disp.y, y1 - min);
        }
        CropHandle::BottomLeft => {
            x0 = clamp(start.x + dx, disp.x, x1 - min);
            y1 = clamp(start.bottom() + dy, y0 + min, disp.bottom());
        }
        CropHandle::BottomRight => {
            x1 = clamp(start.right() + dx, x0 + min, disp.right());
            y1 = clamp(start.bottom() + dy, y0 + min, disp.bottom());
        }
        CropHandle::Top => {
            y0 = clamp(start.y + dy, disp.y, y1 - min);
        }
        CropHandle::Bottom => {
            y1 = clamp(start.bottom() + dy, y0 + min, disp.bottom());
        }
        CropHandle::Left => {
            x0 = clamp(start.x + dx, disp.x, x1 - min);
        }
        CropHandle::Right => {
            x1 = clamp(start.right() + dx, x0 + min, disp.right());
        }
        CropHandle::Move => {
            let nx = clamp(start.x + dx, disp.x, disp.right() - start.w.max(min));
            let ny = clamp(start.y + dy, disp.y, disp.bottom() - start.h.max(min));
            x0 = nx;
            y0 = ny;
            x1 = nx + start.w;
            y1 = ny + start.h;
        }
    }
    // Перенос: размер рамки фиксирован (кроме клампа окна).
    if handle != CropHandle::Move
        && let Some((rw, rh)) = ratio
        && rw > 0.0
        && rh > 0.0
        && let Some(adj) = fit_ratio(handle, x0, y0, x1, y1, rw / rh.max(1.0), disp, min)
    {
        (x0, y0, x1, y1) = adj;
    }
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

/// Подгонка прямоугольника под пропорцию r = w/h относительно закреплённой
/// противоположной стороны ручки. Окно (`disp`) ограничивает результат;
/// при невозможности соблюсти пропорцию — максимально близкий размер.
#[allow(clippy::too_many_arguments)]
fn fit_ratio(
    handle: CropHandle,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    r: f32,
    disp: Rect,
    min: f32,
) -> Option<(f32, f32, f32, f32)> {
    let requested = match handle {
        CropHandle::Move => return None,
        CropHandle::Top | CropHandle::Bottom => y1 - y0,
        CropHandle::Left | CropHandle::Right => (x1 - x0) / r,
        _ => ((x1 - x0) / r).max(y1 - y0),
    };
    let h = requested.max(min).max(min / r).min(disp.h).min(disp.w / r);
    let w = (h * r).min(disp.w);
    // Разворот относительно закреплённой стороны.
    let (nx0, nx1, ny0, ny1) = match handle {
        CropHandle::TopLeft => (x1 - w, x1, y1 - h, y1),
        CropHandle::TopRight => (x0, x0 + w, y1 - h, y1),
        CropHandle::BottomLeft => (x1 - w, x1, y0, y0 + h),
        CropHandle::BottomRight => (x0, x0 + w, y0, y0 + h),
        CropHandle::Top => (
            (x0 + x1) / 2.0 - w / 2.0,
            (x0 + x1) / 2.0 + w / 2.0,
            y1 - h,
            y1,
        ),
        CropHandle::Bottom => (
            (x0 + x1) / 2.0 - w / 2.0,
            (x0 + x1) / 2.0 + w / 2.0,
            y0,
            y0 + h,
        ),
        CropHandle::Left => (
            x1 - w,
            x1,
            (y0 + y1) / 2.0 - h / 2.0,
            (y0 + y1) / 2.0 + h / 2.0,
        ),
        CropHandle::Right => (
            x0,
            x0 + w,
            (y0 + y1) / 2.0 - h / 2.0,
            (y0 + y1) / 2.0 + h / 2.0,
        ),
        CropHandle::Move => return None,
    };
    // Кламп в окно (центрированные ручки могут вылезти за disp).
    let cw = nx1 - nx0;
    let ch = ny1 - ny0;
    let cx = nx0.clamp(disp.x, (disp.right() - cw).max(disp.x));
    let cy = ny0.clamp(disp.y, (disp.bottom() - ch).max(disp.y));
    Some((cx, cy, cx + cw, cy + ch))
}

/// Рамка окна → нормированный кроп (0..1, кламп, минимум CROP_MIN_PX по
/// габаритам отображаемого кадра).
pub fn rect_to_crop(rect: Rect, disp: Rect, frame_w: f32, frame_h: f32) -> CropRect {
    // Минимум в пикселях ОТОБРАЖАЕМОГО кадра — CROP_MIN_PX окна
    // эквивалентен не менее 16 пикселей исходника (масштаб ≤ 1).
    let _ = (frame_w, frame_h);
    let dw = disp.w.max(1.0);
    let dh = disp.h.max(1.0);
    let x0 = ((rect.x - disp.x) / dw).clamp(0.0, 1.0);
    let y0 = ((rect.y - disp.y) / dh).clamp(0.0, 1.0);
    let x1 = ((rect.right() - disp.x) / dw).clamp(0.0, 1.0);
    let y1 = ((rect.bottom() - disp.y) / dh).clamp(0.0, 1.0);
    // Гарантия ненулевого размера (min 16px окна, если disp крупнее).
    let min_nx = (CROP_MIN_PX / dw).min(0.5);
    let min_ny = (CROP_MIN_PX / dh).min(0.5);
    CropRect::new(
        x0.min(x1 - min_nx).max(0.0),
        y0.min(y1 - min_ny).max(0.0),
        x1.max(x0 + min_nx).min(1.0),
        y1.max(y0 + min_ny).min(1.0),
    )
}

/// Нормированный кроп → рамка окна (для отрисовки оверлея).
pub fn crop_to_rect(crop: CropRect, disp: Rect) -> Rect {
    Rect::new(
        disp.x + crop.x0 * disp.w,
        disp.y + crop.y0 * disp.h,
        (crop.x1 - crop.x0) * disp.w,
        (crop.y1 - crop.y0) * disp.h,
    )
}

/// Пресет пропорций кропа: подгонка текущей рамки под соотношение w/h с
/// сохранением центра (кламп в отображаемый кадр, минимум CROP_MIN_PX).
pub fn crop_preset_rect(rect: Rect, ratio: Option<(f32, f32)>, disp: Rect) -> Rect {
    let Some((rw, rh)) = ratio else {
        return rect; // «Свободно» — без изменений
    };
    let target = rw / rh.max(1.0);
    let h = rect
        .h
        .max(rect.w / target)
        .max(CROP_MIN_PX)
        .min(disp.h)
        .min(disp.w / target);
    let w = (h * target).min(disp.w);
    // Центр прежней рамки, кламп в отображаемый кадр.
    let cx = (rect.x + rect.w / 2.0 - w / 2.0).clamp(disp.x, (disp.right() - w).max(disp.x));
    let cy = (rect.y + rect.h / 2.0 - h / 2.0).clamp(disp.y, (disp.bottom() - h).max(disp.y));
    Rect::new(cx, cy, w, h)
}

/// Прямоугольник кадра в пикселях ИСХОДНОГО (неповернутого) кадра.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl FrameRect {
    pub fn width(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f32 {
        self.y1 - self.y0
    }
}

/// Четверть-повороты из градусов метаданных (DISPLAYMATRIX) — строго та же
/// конвенция, что у проверенной [`crate::render::video_pass::rotation_of`]:
/// `deg = 90 → PL_ROTATION_90` (1 четверть CW), `deg = -90 → 270` (3 четверти).
pub fn meta_quarters(deg: f64) -> u8 {
    let q = ((deg / 90.0).round() as i32).rem_euclid(4);
    q as u8
}

/// Кварты поворота метаданных + пользовательские (CW) — итоговая логическая
/// ориентация отображения.
pub fn combined_quarters(meta_deg: f64, user_quarters: u8) -> u8 {
    (meta_quarters(meta_deg).wrapping_add(user_quarters % 4)) % 4
}

/// Нормированный кроп в координатах ОТОБРАЖЕНИЯ → прямоугольник в пикселях
/// исходного кадра.
///
/// Порядок операций соответствует отображению `flip(R(q)(frame))`:
/// сначала инвертируются флипы отображения, затем кроп переносится через
/// обратный поворот в координаты кадра. Итог строго x0<x1, y0<y1.
pub fn crop_to_frame(
    crop: CropRect,
    quarters: u8,
    flip_h: bool,
    flip_v: bool,
    w: u32,
    h: u32,
) -> FrameRect {
    let q = quarters % 4;
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    // Отображаемые размеры (после поворота).
    let (dw, dh) = if q % 2 == 1 { (h, w) } else { (w, h) };
    // 1. Инверсия флипов отображения (зеркало оси).
    let (mut x0, mut x1) = (crop.x0, crop.x1);
    let (mut y0, mut y1) = (crop.y0, crop.y1);
    if flip_h {
        (x0, x1) = (1.0 - x1, 1.0 - x0);
    }
    if flip_v {
        (y0, y1) = (1.0 - y1, 1.0 - y0);
    }
    // 2. В пиксели отображения.
    let (dx0, dx1, dy0, dy1) = (x0 * dw, x1 * dw, y0 * dh, y1 * dh);
    // 3. Обратный поворот в координаты кадра (q = поворот CW отображения).
    let (fx0, fx1, fy0, fy1) = match q {
        1 => (dy0, dy1, h - dx1, h - dx0),
        2 => (w - dx1, w - dx0, h - dy1, h - dy0),
        3 => (w - dy1, w - dy0, dx0, dx1),
        _ => (dx0, dx1, dy0, dy1),
    };
    FrameRect {
        x0: fx0.min(fx1),
        y0: fy0.min(fy1),
        x1: fx0.max(fx1),
        y1: fy0.max(fy1),
    }
}

/// Letterbox-прямоугольник отображения кадра `fw × fh` (после кропа, в
/// пикселях исходника) с учётом SAR, четверти поворота и режима аспекта.
/// Возвращает (x, y, w, h) в пикселях окна (y вниз) — тот же контракт, что
/// у прежнего `dest_rect`.
#[allow(clippy::too_many_arguments)]
pub fn dest_rect_edits(
    fw: f32,
    fh: f32,
    sar: f32,
    quarters: u8,
    aspect: AspectMode,
    win_w: f32,
    win_h: f32,
) -> (f32, f32, f32, f32) {
    let q = quarters % 4;
    // SAR stretches the encoded x axis, vertical after a quarter turn.
    let sw = fw
        * if sar.is_finite() && sar > 0.0 {
            sar
        } else {
            1.0
        };
    let (mut aw, ah) = if q % 2 == 1 { (fh, sw) } else { (sw, fh) };
    if aw <= 0.0 || ah <= 0.0 || win_w <= 0.0 || win_h <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let scale = match aspect {
        AspectMode::Fill => (win_w / aw).max(win_h / ah),
        AspectMode::Auto => (win_w / aw).min(win_h / ah),
        other => {
            let r = other.ratio().unwrap_or(1.0);
            // Фиксированный аспекта: подгон по высоте (aw' = ah·r),
            // при нехватке ширины — по ширине.
            let aw2 = ah * r;
            let s = (win_w / aw2).min(win_h / ah);
            aw = aw2;
            s
        }
    };
    let dw = aw * scale;
    let dh = ah * scale;
    ((win_w - dw) / 2.0, (win_h - dh) / 2.0, dw, dh)
}

// ---------------------------------------------------------------------------
// Скорость и покадровый шаг
// ---------------------------------------------------------------------------

/// Диапазон скорости воспроизведения (UI-слайдер и DSP-клампы).
pub const SPEED_MIN: f32 = 0.25;
pub const SPEED_MAX: f32 = 4.0;
/// Задержка до показа головы очереди в РЕАЛЬНОМ времени: деление
/// медиа-интервала на скорость (`wall_delay = (pts − clock) / speed`).
/// На 2x–4x перерисовки приходят в 2–4 раза чаще (без «тормозов»), на
/// 0.25x–0.5x — реже (без спама лишними кадрами).
pub fn wall_delay_us(pts_us: u64, clock_us: u64, speed: f32) -> u64 {
    let delta = pts_us.saturating_sub(clock_us);
    let speed = if speed.is_finite() && speed > 0.05 {
        speed
    } else {
        1.0
    };
    ((delta as f64 / f64::from(speed)).round() as u64).max(1)
}

// ---------------------------------------------------------------------------
// Цвет: слайдеры ↔ ColorAdjustment
// ---------------------------------------------------------------------------

/// Порядок слайдеров панели «Цвет видео» (подписи — в VideoColorPanel).
pub const COLOR_FIELDS: usize = 12;

/// Диапазоны параметров (min, max): позиция слайдера 0..1 масштабируется.
fn color_range(field: usize) -> (f32, f32) {
    match field {
        0 => (-1.0, 1.0),      // brightness
        1 => (0.25, 3.0),      // contrast
        2 => (0.0, 3.0),       // saturation
        3 => (0.25, 4.0),      // gamma
        4 => (-3.0, 3.0),      // exposure (EV)
        5 => (-1.0, 1.0),      // temperature
        6 => (-1.0, 1.0),      // tint
        7 => (0.0, 2.0),       // sharpen
        8..=10 => (-1.0, 1.0), // shadows, highlights, vignette
        _ => (0.0, 1.0),       // sepia
    }
}

/// Нейтральное значение параметра (риска слайдера и сброс двойным кликом).
fn color_neutral(field: usize) -> f32 {
    match field {
        0 | 4 | 5 | 6 => 0.0,
        1..=3 => 1.0,
        _ => 0.0,
    }
}

/// Значение параметра из состояния цвета.
pub fn color_field_value(color: &ColorAdjustment, field: usize) -> f32 {
    match field {
        0 => color.brightness,
        1 => color.contrast,
        2 => color.saturation,
        3 => color.gamma,
        4 => color.exposure,
        5 => color.temperature,
        6 => color.tint,
        7 => color.sharpen,
        8 => color.shadows,
        9 => color.highlights,
        10 => color.vignette,
        _ => color.filter,
    }
}

/// Установить параметр из позиции слайдера 0..1.
pub fn set_color_field(color: &mut ColorAdjustment, field: usize, pos: f32) {
    let pos = pos.clamp(0.0, 1.0);
    let (lo, hi) = color_range(field);
    let v = lo + (hi - lo) * pos;
    match field {
        0 => color.brightness = v,
        1 => color.contrast = v,
        2 => color.saturation = v,
        3 => color.gamma = v,
        4 => color.exposure = v,
        5 => color.temperature = v,
        6 => color.tint = v,
        7 => color.sharpen = v,
        8 => color.shadows = v,
        9 => color.highlights = v,
        10 => color.vignette = v,
        _ => color.filter = v,
    }
}

/// Позиция слайдера 0..1 из значения параметра.
pub fn color_field_pos(color: &ColorAdjustment, field: usize) -> f32 {
    let (lo, hi) = color_range(field);
    ((color_field_value(color, field) - lo) / (hi - lo)).clamp(0.0, 1.0)
}

/// Позиция риски нейтрали (None — риска не нужна).
pub fn color_field_center(field: usize) -> Option<f32> {
    let (lo, hi) = color_range(field);
    let n = color_neutral(field);
    if n == lo {
        None
    } else {
        Some(((n - lo) / (hi - lo)).clamp(0.0, 1.0))
    }
}

/// Текстовое значение слайдера («+0.05», «1.00»).
pub fn color_field_text(color: &ColorAdjustment, field: usize) -> String {
    let v = color_field_value(color, field);
    match field {
        // Кратные 1.0 (нейтрал ≠ 0) — без знака, два знака после точки.
        1..=3 | 7 | 11 => format!("{v:.2}"),
        _ => format!("{v:+.2}"),
    }
}

/// Ручной ввод значения: parse → позиция слайдера. `false` — не число.
pub fn set_color_value_text(color: &mut ColorAdjustment, field: usize, text: &str) -> bool {
    let text = text.trim().replace(',', ".");
    let Some(v) = text.parse::<f32>().ok().filter(|v| v.is_finite()) else {
        return false;
    };
    let (lo, hi) = color_range(field);
    let pos = ((v.clamp(lo, hi)) - lo) / (hi - lo);
    set_color_field(color, field, pos);
    true
}

/// Сброс одного параметра (двойной клик по слайдеру).
pub fn reset_color_field(color: &mut ColorAdjustment, field: usize) {
    set_color_field(color, field, color_field_center(field).unwrap_or(0.0));
}

// ---------------------------------------------------------------------------
// Состояние правок + история
// ---------------------------------------------------------------------------

/// Relative viewport controls. No window coordinates or decoded data.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VideoView {
    quarters: u8,
    pan_x: i8,
    pan_y: i8,
}

impl VideoView {
    pub fn percent(self) -> i32 {
        100 + 25 * i32::from(self.quarters)
    }

    pub fn adjust(&mut self, zoom: i32, x: i32, y: i32) {
        if (zoom, x, y) == (0, 0, 0) {
            *self = Self::default();
            return;
        }
        self.quarters = i32::from(self.quarters).saturating_add(zoom).clamp(0, 12) as u8;
        self.pan_x = i32::from(self.pan_x).saturating_add(x).clamp(-4, 4) as i8;
        self.pan_y = i32::from(self.pan_y).saturating_add(y).clamp(-4, 4) as i8;
    }

    /// Positive pan reveals the right/bottom. Center a letterboxed axis
    /// and never expose background past an edge, including after resize.
    pub fn apply(
        self,
        base: (f32, f32, f32, f32),
        width: f32,
        height: f32,
    ) -> (f32, f32, f32, f32) {
        if self == Self::default() {
            return base;
        }
        let scale = self.percent() as f32 / 100.0;
        let (w, h) = (base.2 * scale, base.3 * scale);
        let offset = |space: f32, pan: i8| (space + space.min(0.0) * f32::from(pan) / 4.0) * 0.5;
        (
            offset(width - w, self.pan_x),
            offset(height - h, self.pan_y),
            w,
            h,
        )
    }
}

/// Неразрушающий стек правок видео (геометрия + цвет). Скорость и петля
/// A/B — состояние воспроизведения, сюда не входят.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VideoEdits {
    /// Пользовательский поворот: четверти по часовой от ориентации метаданных.
    pub quarter_turns: u8,
    /// Отражение по горизонтали (в пространстве отображения).
    pub flip_h: bool,
    /// Отражение по вертикали (в пространстве отображения).
    pub flip_v: bool,
    /// Режим соотношения сторон.
    pub aspect: AspectMode,
    pub view: VideoView,
    /// Кроп в нормированных координатах исходника (None — нет).
    pub crop: Option<CropRect>,
    /// Цветокоррекция (та же математика, что у редактора изображений).
    pub color: ColorAdjustment,
}

impl VideoEdits {
    pub fn frame_crop(&self, w: u32, h: u32) -> Option<FrameRect> {
        self.crop.map(|c| crop_to_frame(c, 0, false, false, w, h))
    }

    pub fn apply_crop(&mut self, draft: Option<CropRect>, angle: f64) {
        let q = combined_quarters(angle, self.quarter_turns);
        self.crop = draft
            .map(|c| {
                let f = crop_to_frame(c, q, self.flip_h, self.flip_v, 1, 1);
                CropRect::new(f.x0, f.y0, f.x1, f.y1)
            })
            .filter(|c| *c != CropRect::new(0.0, 0.0, 1.0, 1.0));
    }

    pub fn crop_draft(&self, angle: f64) -> Option<CropRect> {
        let q = combined_quarters(angle, self.quarter_turns);
        self.crop.map(|c| {
            // Invert the display-to-source map in reverse order.
            let r = crop_to_frame(c, (4 - q) % 4, false, false, 1, 1);
            let f = crop_to_frame(
                CropRect::new(r.x0, r.y0, r.x1, r.y1),
                0,
                self.flip_h,
                self.flip_v,
                1,
                1,
            );
            CropRect::new(f.x0, f.y0, f.x1, f.y1)
        })
    }

    /// Все правки нейтральны (GPU-пасс не нужен, сравнение «До/После» пусто).
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }
}

/// История правок видео: undo/redo, dedup одинаковых состояний.
/// Стек никогда не пуст (конструируется с одним нейтральным состоянием).
#[derive(Debug, Clone)]
pub struct VideoEditHistory {
    stack: Vec<VideoEdits>,
    index: usize,
}

impl Default for VideoEditHistory {
    fn default() -> Self {
        Self::new(VideoEdits::default())
    }
}

impl VideoEditHistory {
    /// Новая история с начальным состоянием.
    pub fn new(initial: VideoEdits) -> Self {
        Self {
            stack: vec![initial],
            index: 0,
        }
    }

    pub fn current(&self) -> &VideoEdits {
        // Инвариант: стек непуст, index в пределах стека (push/undo/redo).
        let i = self.index.min(self.stack.len() - 1);
        &self.stack[i]
    }

    /// Число шагов истории (диагностика/тесты).
    #[allow(dead_code)]
    pub fn steps(&self) -> usize {
        self.stack.len()
    }

    fn default_state() -> VideoEdits {
        VideoEdits::default()
    }

    /// Зафиксировать новое состояние (конец жеста слайдера / кнопка).
    /// Одинаковые подряд состояния не дублируются.
    pub fn push_state(&mut self, state: VideoEdits) {
        if self.current() == &state {
            return;
        }
        self.stack.truncate(self.index + 1);
        self.stack.push(state);
        // Ограничение истории: 100 шагов достаточно для сессии.
        if self.stack.len() > 100 {
            self.stack.remove(0);
        }
        self.index = self.stack.len() - 1;
    }

    /// Изменить текущее состояние БЕЗ записи шага истории (живой драг
    /// слайдера: шаг фиксируется `push_state` на drag-end — состояние ДО
    /// движения вызывающий сохраняет и кладёт первым).
    pub fn update_current(&mut self, state: VideoEdits) {
        if self.stack.is_empty() {
            self.stack.push(state);
            self.index = 0;
            return;
        }
        let i = self.index.min(self.stack.len() - 1);
        self.stack[i] = state;
    }

    pub fn undo(&mut self) -> Option<&VideoEdits> {
        if self.index > 0 {
            self.index -= 1;
            Some(self.current())
        } else {
            None
        }
    }

    pub fn redo(&mut self) -> Option<&VideoEdits> {
        if self.index + 1 < self.stack.len() {
            self.index += 1;
            Some(self.current())
        } else {
            None
        }
    }

    pub fn can_undo(&self) -> bool {
        self.index > 0
    }

    pub fn can_redo(&self) -> bool {
        self.index + 1 < self.stack.len()
    }

    /// Сброс истории (новый файл).
    pub fn reset(&mut self) {
        *self = Self::new(Self::default_state());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Скорость и шаг ----

    #[test]
    fn wall_delay_divides_by_speed() {
        // Медиа-интервал 100 мс: на 1x — 100 мс, на 4x — 25 мс (не тормозит),
        // на 0.25x — 400 мс (не спамит лишними кадрами).
        assert_eq!(wall_delay_us(1_100_000, 1_000_000, 1.0), 100_000);
        assert_eq!(wall_delay_us(1_100_000, 1_000_000, 4.0), 25_000);
        assert_eq!(wall_delay_us(1_100_000, 1_000_000, 0.25), 400_000);
        // Голова позади часов — ноль (кадр «на время»).
        assert_eq!(wall_delay_us(1_000_000, 1_100_000, 2.0), 1);
        // Некорректная скорость не делит на ноль.
        assert_eq!(wall_delay_us(1_100_000, 1_000_000, 0.0), 100_000);
    }

    // ---- Кроп: хит-тест и драг ----

    fn disp() -> Rect {
        Rect::new(100.0, 50.0, 800.0, 450.0)
    }

    #[test]
    fn crop_hit_test_priority() {
        let r = Rect::new(200.0, 100.0, 400.0, 300.0);
        assert_eq!(crop_hit_test(200.0, 100.0, r), Some(CropHandle::TopLeft));
        assert_eq!(
            crop_hit_test(600.0, 400.0, r),
            Some(CropHandle::BottomRight)
        );
        assert_eq!(crop_hit_test(400.0, 100.0, r), Some(CropHandle::Top));
        assert_eq!(crop_hit_test(600.0, 250.0, r), Some(CropHandle::Right));
        assert_eq!(crop_hit_test(350.0, 200.0, r), Some(CropHandle::Move));
        assert_eq!(
            crop_hit_test(150.0, 200.0, r),
            None,
            "вне рамки — новое выделение"
        );
    }

    #[test]
    fn crop_stays_on_same_source_pixels_after_orientation_and_resize() {
        let mut edits = VideoEdits::default();
        edits.apply_crop(Some(CropRect::new(0.25, 0.0, 0.75, 0.25)), 0.0);
        let source = edits.frame_crop(640, 480).unwrap();
        assert_eq!(
            (source.x0, source.y0, source.x1, source.y1),
            (160., 0., 480., 120.)
        );
        for q in 0..4 {
            edits.quarter_turns = q;
            for (h, v) in [(true, true), (false, true), (true, false), (false, false)] {
                edits.flip_h = h;
                edits.flip_v = v;
                let draft = edits.crop_draft(90.).unwrap();
                let resized = Rect::new(40., 10., 512., 384.);
                let rect = crop_to_rect(draft, resized);
                edits.apply_crop(Some(rect_to_crop(rect, resized, 640., 480.)), 90.);
                assert_eq!(edits.frame_crop(640, 480), Some(source));
            }
        }
        edits.apply_crop(None, 90.);
        assert_eq!(edits.crop, None);
    }

    #[test]
    fn crop_drag_survives_tiny_or_stale_display() {
        let d = Rect::new(20., 7., 6., 4.);
        for handle in [
            CropHandle::Move,
            CropHandle::TopLeft,
            CropHandle::BottomRight,
        ] {
            let r = crop_apply_drag(handle, disp(), 10., 5., d, CROP_MIN_PX, Some((16., 9.)));
            assert!(d.contains(r.x, r.y) && d.contains(r.right(), r.bottom()));
        }
    }

    #[test]
    fn crop_drag_moves_and_clamps() {
        let d = disp();
        let start = Rect::new(300.0, 150.0, 300.0, 200.0);
        // Перенос: смещение на (50, 30).
        let m = crop_apply_drag(CropHandle::Move, start, 50.0, 30.0, d, CROP_MIN_PX, None);
        assert_eq!((m.x, m.y, m.w, m.h), (350.0, 180.0, 300.0, 200.0));
        // Перенос за край окна — кламп.
        let m = crop_apply_drag(CropHandle::Move, start, 10_000.0, 0.0, d, CROP_MIN_PX, None);
        assert_eq!(m.right(), 900.0, "рамка прижата к правому краю disp");
        // Угол: минимальный размер соблюдён.
        let s = crop_apply_drag(
            CropHandle::TopLeft,
            start,
            320.0,
            195.0,
            d,
            CROP_MIN_PX,
            None,
        );
        assert!(
            s.w >= CROP_MIN_PX && s.h >= CROP_MIN_PX,
            "минимальный кроп {s:?}"
        );
        assert_eq!(
            (s.right(), s.bottom()),
            (600.0, 350.0),
            "противоположный угол закреплён"
        );
    }

    #[test]
    fn crop_drag_ratio_and_min() {
        let d = disp();
        let start = Rect::new(300.0, 100.0, 100.0, 100.0);
        // 1:1 через нижний-правый угол: растягиваем вправо на 200 — высота следует.
        let r = crop_apply_drag(
            CropHandle::BottomRight,
            start,
            200.0,
            0.0,
            d,
            CROP_MIN_PX,
            Some((1.0, 1.0)),
        );
        assert!((r.w - r.h).abs() < 0.01, "квадрат сохранён: {r:?}");
        // Стороны с пропорцией: нижняя сторона ведёт ширину (16:9).
        let b = crop_apply_drag(
            CropHandle::Bottom,
            start,
            0.0,
            260.0,
            d,
            CROP_MIN_PX,
            Some((16.0, 9.0)),
        );
        assert!(
            (b.w / b.h - 16.0 / 9.0).abs() < 0.05,
            "16:9 сохранён: {b:?}"
        );
    }

    #[test]
    fn rect_crop_roundtrip() {
        let d = disp();
        let rect = Rect::new(260.0, 140.0, 480.0, 270.0);
        let crop = rect_to_crop(rect, d, 1920.0, 1080.0);
        let back = crop_to_rect(crop, d);
        assert!((back.x - rect.x).abs() < 0.01);
        assert!((back.y - rect.y).abs() < 0.01);
        assert!((back.w - rect.w).abs() < 0.01);
        assert!((back.h - rect.h).abs() < 0.01);
        // Кроп всегда внутри 0..1.
        assert!(crop.x0 >= 0.0 && crop.x1 <= 1.0 && crop.y0 >= 0.0 && crop.y1 <= 1.0);
        assert!(crop.x1 > crop.x0 && crop.y1 > crop.y0);
    }

    // ---- Ориентация: кроп через поворот/флипы ----

    #[test]
    fn crop_to_frame_identity() {
        let c = CropRect::new(0.25, 0.25, 0.75, 0.75);
        let f = crop_to_frame(c, 0, false, false, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (480.0, 270.0, 1440.0, 810.0));
    }

    #[test]
    fn crop_to_frame_rotations() {
        // Поворот 90° CW: центр кадра остаётся в центре.
        let c = CropRect::new(0.0, 0.0, 1.0, 1.0);
        let f = crop_to_frame(c, 1, false, false, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (0.0, 0.0, 1920.0, 1080.0));
        // Верхняя половина отображения (q=1) — ЛЕВЫЙ столбец кадра:
        // display (0..dw, 0..h/2) → frame x = dy0..dy1 = 0..w/2.
        let top = CropRect::new(0.0, 0.0, 1.0, 0.5);
        let f = crop_to_frame(top, 1, false, false, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (0.0, 0.0, 960.0, 1080.0));
        // 180°: верхняя половина отображения — нижняя половина кадра.
        let f = crop_to_frame(top, 2, false, false, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (0.0, 540.0, 1920.0, 1080.0));
        // 90° CCW (q=3): верхняя половина отображения — правый столбец кадра.
        let f = crop_to_frame(top, 3, false, false, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (960.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn crop_to_frame_flips() {
        let top = CropRect::new(0.0, 0.0, 1.0, 0.5);
        // Флип по вертикали отображения: верхняя половина → нижняя (q=0).
        let f = crop_to_frame(top, 0, false, true, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (0.0, 540.0, 1920.0, 1080.0));
        // Флип по горизонтали при q=0 не меняет полнодиапазонный кроп по x.
        let left = CropRect::new(0.0, 0.0, 0.5, 1.0);
        let f = crop_to_frame(left, 0, true, false, 1920, 1080);
        assert_eq!((f.x0, f.y0, f.x1, f.y1), (960.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn meta_quarters_direction() {
        // Конвенция идентична video_pass::rotation_of (deg → PL_ROTATION).
        assert_eq!(meta_quarters(0.0), 0);
        assert_eq!(meta_quarters(90.0), 1);
        assert_eq!(meta_quarters(-90.0), 3);
        assert_eq!(meta_quarters(270.0), 3);
        assert_eq!(meta_quarters(-180.0), 2);
        assert_eq!(meta_quarters(360.0), 0);
    }

    // ---- Аспект ----

    #[test]
    fn rotated_anamorphic_view_preserves_edges_and_letterbox() {
        let fit = dest_rect_edits(
            720.0,
            576.0,
            16.0 / 15.0,
            1,
            AspectMode::Auto,
            1200.0,
            768.0,
        );
        assert!((fit.2 - 576.0).abs() < 0.001);
        assert!((fit.3 - 768.0).abs() < 0.001);
        let mut view = VideoView::default();
        view.adjust(4, 4, -4);
        let (x, y, w, h) = view.apply(fit, 1200.0, 768.0);
        assert!((x - 24.0).abs() < 0.001 && y == 0.0);
        assert!((w - 1152.0).abs() < 0.001 && (h - 1536.0).abs() < 0.001);
        view.adjust(99, 99, 99);
        assert_eq!(view.percent(), 400);
        let (x, y, w, h) = view.apply(fit, 1200.0, 768.0);
        assert_eq!((x + w, y + h), (1200.0, 768.0));
        view.adjust(0, 0, 0);
        assert_eq!(view.apply(fit, 1200.0, 768.0), fit);
    }

    #[test]
    fn dest_rect_aspect_modes() {
        // 4:3 источник 640x480 в квадратном окне 720x720: fit по ширине,
        // letterbox сверху/снизу (высота 540, dy = 90).
        let (dx, dy, dw, dh) =
            dest_rect_edits(640.0, 480.0, 1.0, 0, AspectMode::Auto, 720.0, 720.0);
        assert_eq!((dw, dh), (720.0, 540.0));
        assert_eq!((dx, dy), (0.0, 90.0));

        // Растянуть в 16:9: aw' = 720*(16/9)=1280 > окна → fit по ширине.
        let (dx, _dy, dw, dh) =
            dest_rect_edits(640.0, 480.0, 1.0, 0, AspectMode::W16H9, 720.0, 720.0);
        assert!(
            (dw / dh - 16.0 / 9.0).abs() < 0.01,
            "пропорция 16:9: {dw}/{dh}"
        );
        assert!(
            dh < 720.0 && dx.abs() < 0.01,
            "вписан по ширине с letterbox"
        );

        // Заполнить окно: cover — обе стороны ≥ окна, излишки за краем.
        let (dx, dy, dw, dh) =
            dest_rect_edits(640.0, 360.0, 1.0, 0, AspectMode::Fill, 720.0, 720.0);
        assert!(dw >= 720.0 && dh >= 720.0, "cover: {dw}x{dh}");
        assert!(dx <= 0.0 && dy <= 0.0, "центрирован с выходом за края");

        // SAR 2.0 в Auto: удвоенная ширина.
        let (_dx, _dy, dw, _dh) =
            dest_rect_edits(100.0, 100.0, 2.0, 0, AspectMode::Auto, 400.0, 100.0);
        assert!((dw - 200.0).abs() < 0.01);

        // Поворот 90 меняет стороны местами.
        let (_dx, _dy, dw, dh) =
            dest_rect_edits(1920.0, 1080.0, 1.0, 1, AspectMode::Auto, 1000.0, 2000.0);
        assert!(
            (dw - 1000.0).abs() < 0.01,
            "fit по ширине (высота поворота 1080)"
        );
        assert!((dh - 1777.78).abs() < 0.5);
    }

    // ---- Цвет: слайдеры ----

    #[test]
    fn color_slider_roundtrip() {
        let mut c = ColorAdjustment::default();
        for f in 0..COLOR_FIELDS {
            let center = color_field_center(f).unwrap_or(0.0);
            assert!(
                (color_field_pos(&c, f) - center).abs() < 1e-4,
                "нейтраль поля {f}"
            );
            set_color_field(&mut c, f, 0.75);
            let (lo, hi) = color_range(f);
            let v = color_field_value(&c, f);
            assert!((v - (lo + (hi - lo) * 0.75)).abs() < 1e-4, "поле {f} = {v}");
            let pos = color_field_pos(&c, f);
            assert!((pos - 0.75).abs() < 1e-4, "позиция поля {f} = {pos}");
        }
    }

    #[test]
    fn color_manual_input() {
        let mut c = ColorAdjustment::default();
        // Гамма 2.0: в диапазоне 0.25..4.
        assert!(set_color_value_text(&mut c, 3, "2.0"));
        assert!((c.gamma - 2.0).abs() < 1e-4);
        // Запятая как разделитель.
        assert!(set_color_value_text(&mut c, 0, "0,5"));
        assert!((c.brightness - 0.5).abs() < 1e-4);
        // Выход за диапазон клампится.
        assert!(set_color_value_text(&mut c, 4, "10"));
        assert!((c.exposure - 3.0).abs() < 1e-4);
        // Мусор — false, состояние не изменено.
        assert!(!set_color_value_text(&mut c, 1, "abc"));
    }

    #[test]
    fn video_tone_controls_reach_snapshot_pixels_and_reset() {
        let mut c = ColorAdjustment::default();
        assert!(!set_color_value_text(&mut c, 8, "NaN"));
        assert!(!set_color_value_text(&mut c, 9, "Inf"));
        for (i, text) in [(8, "0.5"), (9, "-0.5"), (10, "-1"), (11, "1")] {
            assert!(set_color_value_text(&mut c, i, text));
        }
        let mut pixels = [128, 128, 128, 255].repeat(9);
        c.apply_u8(&mut pixels, 3, 3);
        assert!(pixels[0] < pixels[16]);
        assert!(pixels[16] > pixels[17] && pixels[17] > pixels[18]);
        assert_eq!(pixels[19], 255);
        for i in 8..COLOR_FIELDS {
            reset_color_field(&mut c, i);
        }
        assert!(c.is_neutral());
    }

    #[test]
    fn color_reset_field() {
        let mut c = ColorAdjustment {
            contrast: 2.5,
            ..Default::default()
        };
        reset_color_field(&mut c, 1);
        assert!((c.contrast - 1.0).abs() < 1e-4);
        reset_color_field(&mut c, 0);
        assert!(c.brightness.abs() < 1e-6);
    }

    // ---- История правок ----

    #[test]
    fn history_undo_redo_dedup() {
        let mut h = VideoEditHistory::new(VideoEdits::default());
        let s1 = VideoEdits {
            quarter_turns: 1,
            ..Default::default()
        };
        h.push_state(s1.clone());
        assert!(h.can_undo());
        assert!(!h.can_redo());

        // Dedup: то же состояние не создаёт шаг.
        h.push_state(s1.clone());
        assert_eq!(h.steps(), 2);

        let mut s2 = s1.clone();
        s2.flip_h = true;
        h.push_state(s2.clone());
        assert_eq!(*h.current(), s2);

        assert_eq!(h.undo(), Some(&s1));
        assert_eq!(h.undo(), Some(&VideoEdits::default()));
        assert!(h.undo().is_none(), "дно истории");
        assert_eq!(h.redo(), Some(&s1));
        assert_eq!(h.redo(), Some(&s2));
        assert!(h.redo().is_none());

        // Новая правка после undo обрезает redo-ветку.
        let _ = h.undo();
        let s3 = VideoEdits {
            crop: Some(CropRect::new(0.0, 0.0, 0.5, 0.5)),
            ..Default::default()
        };
        h.push_state(s3.clone());
        assert_eq!(*h.current(), s3);
        assert!(!h.can_redo());
        assert!(h.can_undo());

        h.reset();
        assert!(!h.can_undo() && !h.can_redo());
        assert!(h.current().is_neutral());
    }
}
