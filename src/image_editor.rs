//! Контроллер редактора изображений (UI-поток): повороты/отражения, кроп с
//! рамкой и ручками, ресайз, цветокоррекция, undo/сброс и экспорт.
//!
//! Разделение труда (инвариант AGENT.md №3 - UI-поток не читает диск и не
//! декодирует):
//! - мгновенные GPU-операции (`render/image_pass.rs`): ориентация в одной
//!   текстуре через `pl_frame.rotation` + `pl_plane.flipped`, кроп как
//!   отображаемая область буфера, цветокоррекция через `pl_color_adjustment`;
//! - пиксельные операции (ресайз, выпекание ориентации для изображений
//!   больше текстуры, экспорт-кодирование) - в рабочих потоках, результаты
//!   возвращаются каналом и применяются в poll-таймере (живёт только пока
//!   есть задачи);
//! - чистая математика трансформаций - `render/image_edit.rs` (юнит-тесты).

use std::cell::{Ref, RefCell, RefMut};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use slint::ComponentHandle;

use crate::render::Renderer;
use crate::render::image_edit::{
    ColorAdjustment, ExportFormat, Orientation, Rect, ResizeMethod, compute_histogram, crop_pixels,
    export_pixels, render_histogram, resize_pixels,
};
use crate::render::image_pass::{BgMode, DecodedImage, EditSnapshot, FitMode, Pixels};

/// Максимальная глубина undo-истории (буферы - Arc, память растёт только
/// при операциях, меняющих буфер: ресайз/выпекание).
const MAX_UNDO: usize = 12;

/// Радиус захвата угловой ручки рамки кропа (логические пиксели UI).
const HANDLE_RADIUS_LOG: f32 = 16.0;

/// Размер живой гистограммы (рендерится в slint::Image, см. requirements):
/// 256 бинов × 68 px - компактная полоса в панели цветокоррекции.
const HIST_W: usize = 256;
const HIST_H: usize = 68;

/// Буфер обмена коррекций между фото (Ctrl+Shift+C / Ctrl+Shift+V).
#[derive(Debug, Clone, Copy)]
struct CorrectionClipboard {
    color: ColorAdjustment,
    straighten: f32,
    straighten_auto: bool,
    preset: i32,
}

/// Задача рабочего потока (тип определяет применение результата).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditTask {
    /// Ресайз отображаемой области (кроп выпекается в буфер).
    Resize,
    /// Выпекание ориентации в буфер (изображение больше текстуры).
    BakeOrientation(Orientation),
    /// Экспорт в файл (буфер не меняется).
    Export,
    /// Копирование текущего изображения (с правками) в буфер обмена
    /// как PNG - пиксели в память, `wl-copy -t image/png`.
    CopyImage,
}

struct EditResult {
    task: EditTask,
    img: anyhow::Result<DecodedImage>,
    /// Кроп, преобразованный вместе с выпеканием ориентации.
    crop: Option<Rect>,
}

/// Ручки рамки кадрирования: 4 угла + 4 стороны.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CropHandle {
    TL,
    TR,
    BL,
    BR,
    Top,
    Bottom,
    Left,
    Right,
}

/// Фаза перетаскивания рамки кропа.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CropDrag {
    /// Рамка не тянется.
    None,
    /// Перемещение рамки целиком: снимок исходной рамки и точки захвата.
    Move {
        start_rect: (f32, f32, f32, f32),
        start_pt: (f32, f32),
    },
    /// Изменение размера ручкой: снимок исходной рамки, тип ручки и точка захвата.
    Resize {
        start_rect: (f32, f32, f32, f32),
        handle: CropHandle,
        start_pt: (f32, f32),
    },
}

/// Состояние UI-контроллера редактора. Живёт в `Rc<RefCell<_>>` UI-потока.
pub struct ImageEditor {
    renderer: Rc<RefCell<Renderer>>,
    ui: slint::Weak<crate::MainWindow>,
    weak_self: Weak<RefCell<ImageEditor>>,
    /// Состояния ПЕРЕД каждой операцией (undo[0] - исходное изображение).
    undo: Vec<EditSnapshot>,
    /// Отменённые состояния для повтора (Redo, Ctrl+Y / Ctrl+Shift+Z).
    redo: Vec<EditSnapshot>,
    /// Исходное состояние файла (для «До/После» - даже если undo вытеснило
    /// старые записи лимитом глубины).
    original: Option<EditSnapshot>,
    /// Состояние на момент входа в режим кропа (откат «Отменой»).
    crop_undo: Option<EditSnapshot>,
    /// Состояние на момент включения «До/После» (возвращается на отпускание).
    compare_saved: Option<EditSnapshot>,
    /// Накопленная целевая ориентация (коалесцированные быстрые нажатия).
    pending_orient: Option<Orientation>,
    /// Ориентация, уже выпеченная в текущий буфер пасса.
    buffer_orient: Orientation,
    /// Целевая ориентация выпекания, которое сейчас в полёте.
    in_flight_target: Option<Orientation>,
    /// Повторяющийся тайлер синхронизации оверлеев до появления первого
    /// кадра (display_mapping требует viewport); останавливается сам.
    sync_timer: Rc<slint::Timer>,
    /// Активные воркеры (busy-состояние UI).
    tasks: usize,
    result_tx: crossbeam_channel::Sender<EditResult>,
    result_rx: crossbeam_channel::Receiver<EditResult>,
    poll_timer: Rc<slint::Timer>,
    /// Текущее перетаскивание рамки кропа.
    drag: CropDrag,
    /// Заблокированная пропорция кропа (отношение сторон, None = свободно).
    crop_ratio: Option<f32>,
    /// Рамка кропа в процессе перетаскивания (ориентированное пространство,
    /// float-координаты пикселей: x0,y0 - левый верх, x1,y1 - правый низ).
    ///
    /// Неразрушающий кроп: картинка в режиме «Обрезать» НЕ меняется на экране
    /// (пасс не трогается), рамка живёт только здесь и в UI-оверлее; пиксели
    /// обрезаются по кнопке «Применить» (или Enter).
    drag_rect: Option<(f32, f32, f32, f32)>,
    /// Пользователь выбирал формат вручную: авто-дефолт (по исходнику)
    /// больше не перетирается при позднем появлении снапшота.
    save_format_touched: bool,
    /// Активный пресет цветокоррекции (0 - Оригинал, −1 - свой набор).
    preset_index: i32,
    /// Буфер коррекций между фото (Ctrl+Shift+C / V); переживает смену файла.
    clipboard_edit: Option<CorrectionClipboard>,
    /// «Сохранить» (Ctrl+S) в полёте: после успешного экспорта сбросить
    /// признак несохранённых изменений (`edited`).
    save_in_place: bool,
}

impl ImageEditor {
    pub fn new(
        renderer: Rc<RefCell<Renderer>>,
        ui: slint::Weak<crate::MainWindow>,
    ) -> Rc<RefCell<Self>> {
        let (tx, rx) = crossbeam_channel::bounded::<EditResult>(8);
        let editor = Rc::new(RefCell::new(Self {
            renderer,
            ui,
            weak_self: Weak::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            original: None,
            crop_undo: None,
            compare_saved: None,
            pending_orient: None,
            buffer_orient: Orientation::default(),
            in_flight_target: None,
            sync_timer: Rc::new(slint::Timer::default()),
            tasks: 0,
            result_tx: tx,
            result_rx: rx,
            poll_timer: Rc::new(slint::Timer::default()),
            drag: CropDrag::None,
            crop_ratio: None,
            drag_rect: None,
            save_format_touched: false,
            preset_index: 0,
            clipboard_edit: None,
            save_in_place: false,
        }));
        // Poll-таймер запускается в start_task() и останавливается в
        // poll_results(), когда задачи кончились (энергосбережение).
        let weak = Rc::downgrade(&editor);
        editor.borrow_mut().weak_self = weak;
        editor
    }

    /// Новый файл: редактор обнуляется (undo-история, режим кропа).
    pub fn reset_for_new_file(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.original = None;
        self.crop_undo = None;
        self.compare_saved = None;
        self.pending_orient = None;
        self.buffer_orient = Orientation::default();
        self.in_flight_target = None;
        self.drag = CropDrag::None;
        self.crop_ratio = None;
        self.drag_rect = None;
        self.preset_index = 0;
        // clipboard_edit НЕ очищается: коррекцию копируют с одного фото и
        // вставляют на другое - это штатный сценарий смены файла.
        if let Some(ui) = self.ui() {
            ui.set_crop_open(false);
            ui.set_color_open(false);
            ui.set_resize_open(false);
            ui.set_save_open(false);
            ui.set_can_undo(false);
            ui.set_can_redo(false);
            ui.set_compare_active(false);
            ui.set_edited(false);
            ui.set_edit_busy(false);
            ui.set_fit_state(FitMode::Fit as u8 as i32);
        }
    }

    fn pass(&self) -> RefMut<'_, crate::render::image_pass::ImagePass> {
        // Проецируем borrow Renderer на его поле-пасс (RefMut::map -
        // один заём на всё время жизни).
        RefMut::map(self.renderer.borrow_mut(), |r| r.image_pass_mut())
    }

    fn pass_ref(&self) -> Option<Ref<'_, crate::render::image_pass::ImagePass>> {
        self.renderer
            .try_borrow()
            .ok()
            .map(|b| Ref::map(b, |r| r.image_pass()))
    }

    fn pass_mut(&self) -> Option<RefMut<'_, crate::render::image_pass::ImagePass>> {
        self.renderer
            .try_borrow_mut()
            .ok()
            .map(|b| RefMut::map(b, |r| r.image_pass_mut()))
    }

    fn ui(&self) -> Option<crate::MainWindow> {
        self.ui.upgrade()
    }

    fn request_redraw(&self) {
        if let Some(ui) = self.ui() {
            ui.window().request_redraw();
        }
    }

    // ------------------------------------------------------------------
    // Undo / сброс
    // ------------------------------------------------------------------

    /// Положить снапшот в undo-историю (состояние ДО операции).
    fn push_snapshot(&mut self, mut snap: EditSnapshot) {
        // Снапшоты не должны удерживать полные CPU-буферы в памяти
        snap.img.release_cpu_pixels();
        // Исходное состояние файла - для «До/После» (undo-стек вытесняет
        // старые записи лимитом, original держится отдельно).
        if self.original.is_none() {
            let mut orig = snap.clone();
            orig.img.release_cpu_pixels();
            self.original = Some(orig);
        }
        self.undo.push(snap);
        // Новая операция обрывает redo-ветку (стандартное поведение).
        self.redo.clear();
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
        if let Some(ui) = self.ui() {
            ui.set_can_undo(true);
            ui.set_can_redo(false);
            ui.set_edited(true);
        }
    }

    fn push_undo(&mut self) {
        // Отдельная переменная: временный RefMut не должен жить до вызова
        // push_snapshot (borrow_mut внутри него).
        let snap = self.pass().edit_snapshot();
        if let Some(snap) = snap {
            self.push_snapshot(snap);
        }
    }

    /// Undo последней операции (буферы - Arc: без копирования пикселей).
    /// Текущее состояние уходит в redo-стек.
    pub fn undo(&mut self) {
        let Some(snap) = self.undo.pop() else { return };
        // Снапшот в отдельную переменную: временный заём пасса не должен
        // жить до мутации self.redo (pass() занимает self на время RefMut).
        let cur = self.pass().edit_snapshot();
        if let Some(cur) = cur {
            self.redo.push(cur);
            if self.redo.len() > MAX_UNDO {
                self.redo.remove(0);
            }
        }
        self.buffer_orient = snap.buffer_orient;
        self.pass().restore_edit(snap);
        self.after_state_change();
        if let Some(ui) = self.ui() {
            ui.set_can_undo(!self.undo.is_empty());
            ui.set_can_redo(true);
        }
    }

    /// Redo (Ctrl+Y / Ctrl+Shift+Z): повтор последней отменённой операции.
    pub fn redo(&mut self) {
        let Some(snap) = self.redo.pop() else { return };
        // Снапшот отдельно (см. undo): RefMut пасса не пересекается с мутацией.
        let cur = self.pass().edit_snapshot();
        if let Some(cur) = cur {
            self.undo.push(cur);
            if self.undo.len() > MAX_UNDO {
                self.undo.remove(0);
            }
        }
        self.buffer_orient = snap.buffer_orient;
        self.pass().restore_edit(snap);
        self.after_state_change();
        if let Some(ui) = self.ui() {
            ui.set_can_undo(true);
            ui.set_can_redo(!self.redo.is_empty());
        }
    }

    /// «До/После»: удержание клавиши `\` или кнопки тулбара. На включение
    /// текущее состояние сохраняется и показывается чистый оригинал (без
    /// кропа/поворота/цвета), на отпускание - правки возвращаются.
    /// Возвращает фактическое состояние режима (без правок сравнивать нечего).
    pub fn set_compare(&mut self, on: bool) -> bool {
        if on {
            if self.compare_saved.is_some() {
                return true; // уже включено (повторное нажатие клавиши)
            }
            let Some(cur) = self.pass().edit_snapshot() else {
                return false;
            };
            let Some(orig) = self.original.clone() else {
                return false;
            };
            self.compare_saved = Some(cur);
            self.buffer_orient = orig.buffer_orient;
            self.pass().restore_edit(orig);
            if let Some(ui) = self.ui() {
                ui.set_compare_active(true);
                ui.window().request_redraw();
            }
            // Гистограмма обязана переключиться на оригинал вместе с кадром.
            self.sync_color_sliders();
            true
        } else {
            let Some(saved) = self.compare_saved.take() else {
                return false;
            };
            self.buffer_orient = saved.buffer_orient;
            self.pass().restore_edit(saved);
            if let Some(ui) = self.ui() {
                ui.set_compare_active(false);
                ui.window().request_redraw();
            }
            self.sync_color_sliders();
            false
        }
    }

    /// Изображение загружено: обновить геометрию оверлеев (кроп-панель может
    /// быть открыта - диагностический KOMA_PANEL=crop).
    pub fn on_image_loaded(&mut self) {
        self.ensure_overlay_synced();
        self.sync_color_sliders();
    }

    /// Полный сброс к исходному изображению (кроп + поворот + ресайз + цвет).
    /// Текущее состояние уходит в redo - сброс сам обратим через Ctrl+Y.
    pub fn reset_all(&mut self) {
        let Some(first) = self.undo.first().cloned() else {
            return;
        };
        // Снапшот отдельно (см. undo): RefMut пасса не пересекается с мутацией.
        let cur = self.pass().edit_snapshot();
        if let Some(cur) = cur {
            self.redo.push(cur);
        }
        self.undo.clear();
        self.buffer_orient = first.buffer_orient;
        self.pass().restore_edit(first);
        self.after_state_change();
        if let Some(ui) = self.ui() {
            ui.set_can_undo(false);
            ui.set_can_redo(!self.redo.is_empty());
            ui.set_edited(false);
        }
    }

    /// Общая хвостовая синхронизация UI после смены состояния.
    fn after_state_change(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_fit_state(self.pass().fit_mode() as u8 as i32);
            ui.window().request_redraw();
        }
        // Undo/redo мог вернуть другой цвет - активный пресет пересчитывается.
        self.preset_index = self.detect_preset();
        self.sync_color_sliders();
        self.sync_crop_ui();
    }

    /// Панель цвета открыта/закрыта: при открытии пересчитать гистограмму
    /// (она считается только когда панель видна - 0% работы в покое).
    pub fn on_color_panel_toggled(&mut self, open: bool) {
        if open {
            self.sync_color_sliders();
        }
    }

    // ------------------------------------------------------------------
    // Ориентация: повороты и отражения
    // ------------------------------------------------------------------

    /// Поворот/отражение: выпекание в буфер рабочим потоком (точная
    /// перестановка пикселей - предпросмотр совпадает с экспортом).
    /// Быстрые нажатия коалесцируются: пока воркер занят, копится целевая
    /// ориентация, выпекается только итог.
    pub fn transform(&mut self, op: fn(Orientation) -> Orientation) {
        // «Текущая» ориентация: накопленная, либо летящая в воркере, либо
        // уже выпеченная в буфере (в этом порядке свежести).
        let cur = self
            .pending_orient
            .or(self.in_flight_target)
            .unwrap_or(self.buffer_orient);
        let target = op(cur);
        if target == cur {
            return;
        }
        self.pending_orient = Some(target);
        if self.tasks == 0 && self.in_flight_target.is_none() {
            self.flush_pending_orient();
        }
    }

    /// Запуск отложенного выпекания: дельта от текущего состояния буфера
    /// до накопленной целевой ориентации.
    fn flush_pending_orient(&mut self) {
        let Some(target) = self.pending_orient.take() else {
            return;
        };
        // Дельта от текущего буфера до накопленной цели.
        let delta = target.compose(self.buffer_orient.inverse());
        if delta.is_neutral() {
            self.buffer_orient = target;
            return;
        }
        self.push_undo();
        self.in_flight_target = Some(target);
        self.spawn_bake(delta);
    }

    // ------------------------------------------------------------------
    // Режимы вписывания
    // ------------------------------------------------------------------

    pub fn set_fit_mode(&mut self, mode: FitMode) {
        self.pass().set_fit_mode(mode);
        if let Some(ui) = self.ui() {
            ui.set_fit_state(mode as u8 as i32);
            ui.window().request_redraw();
        }
    }

    /// Зум колесом сбивает подсветку режима вписывания.
    pub fn note_manual_zoom(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_fit_state(FitMode::Percent as u8 as i32);
        }
    }

    // ------------------------------------------------------------------
    // Фон вокруг изображения
    // ------------------------------------------------------------------

    /// Режим фона (тулбар → «Фон»): 0 Размытый, 1 Тёмный, 2 Шахматный,
    /// 3 Свой цвет (RGB 0..1 из hex-поля).
    pub fn set_bg_mode(&mut self, index: i32, custom_hex: &str) {
        let mode = match index.clamp(0, 3) {
            0 => BgMode::Blur,
            1 => BgMode::Dark,
            2 => BgMode::Checker,
            _ => BgMode::Custom {
                r: 0.09,
                g: 0.09,
                b: 0.13,
            },
        };
        let mode = if let BgMode::Custom { .. } = mode {
            parse_hex_color(custom_hex).map_or(mode, |(r, g, b)| BgMode::Custom { r, g, b })
        } else {
            mode
        };
        self.pass().set_bg_mode(mode);
        self.request_redraw();
    }

    /// Текущий режим фона (индекс 0..3) - для подсветки чипов панели.
    pub fn bg_mode_index(&self) -> i32 {
        match self.pass().bg_mode() {
            BgMode::Blur => 0,
            BgMode::Dark => 1,
            BgMode::Checker => 2,
            BgMode::Custom { .. } => 3,
        }
    }

    /// Текущий «свой цвет» фона (RGB 0..255) - синхронизация пикера.
    pub fn bg_custom_rgb(&self) -> Option<(u8, u8, u8)> {
        match self.pass().bg_mode() {
            BgMode::Custom { r, g, b } => Some((
                (r * 255.0).round().clamp(0.0, 255.0) as u8,
                (g * 255.0).round().clamp(0.0, 255.0) as u8,
                (b * 255.0).round().clamp(0.0, 255.0) as u8,
            )),
            _ => None,
        }
    }

    // ------------------------------------------------------------------
    // Индикатор масштаба (тулбар): точный ввод процента
    // ------------------------------------------------------------------

    /// Точный масштаб из ввода «150» + Enter: зум = (p/100) / fit_scale.
    pub fn set_zoom_percent(&mut self, percent: f32) {
        let p = percent.clamp(2.0, 25_600.0);
        self.pass().set_zoom_percent(p);
        self.request_redraw();
    }

    // ------------------------------------------------------------------
    // Цветокоррекция (значение слайдера - 0..1, ЛИНЕЙНЫЙ маппинг: дефолт
    // каждого параметра в заданной точке шкалы; у симметричных - ровно 0.5,
    // у резкости/фильтра - левый край 0.0)
    // ------------------------------------------------------------------

    /// Диапазон и нейтраль параметра по индексу (общая таблица CPU/UI):
    /// 0 яркость, 1 контраст, 2 насыщенность, 3 гамма, 4 экспозиция,
    /// 5 тени, 6 света, 7 температура, 8 тинт, 9 резкость, 10 виньетка,
    /// 11 сила фильтра, 12 поворот (градусы).
    fn color_range(field: usize) -> (f32, f32, f32) {
        match field {
            0 => (-1.0, 1.0, 0.0),
            1 => (0.0, 2.0, 1.0),
            2 => (0.0, 2.0, 1.0),
            3 => (0.2, 1.8, 1.0),
            4 => (-3.0, 3.0, 0.0),
            5 => (-1.0, 1.0, 0.0),
            6 => (-1.0, 1.0, 0.0),
            7 => (-1.0, 1.0, 0.0),
            8 => (-1.0, 1.0, 0.0),
            9 => (0.0, 2.0, 0.0),
            10 => (-1.0, 1.0, 0.0),
            11 => (0.0, 1.0, 0.0),
            _ => (-45.0, 45.0, 0.0),
        }
    }

    /// Чтение параметра коррекции по индексу (только тесты: сверка нейтралей
    /// таблицы с ColorAdjustment::default).
    #[cfg(test)]
    fn color_get(c: ColorAdjustment, field: usize) -> f32 {
        match field {
            0 => c.brightness,
            1 => c.contrast,
            2 => c.saturation,
            3 => c.gamma,
            4 => c.exposure,
            5 => c.shadows,
            6 => c.highlights,
            7 => c.temperature,
            8 => c.tint,
            9 => c.sharpen,
            10 => c.vignette,
            11 => c.filter,
            _ => 0.0,
        }
    }

    /// Запись параметра коррекции по индексу.
    fn color_set(c: &mut ColorAdjustment, field: usize, v: f32) {
        match field {
            0 => c.brightness = v,
            1 => c.contrast = v,
            2 => c.saturation = v,
            3 => c.gamma = v,
            4 => c.exposure = v,
            5 => c.shadows = v,
            6 => c.highlights = v,
            7 => c.temperature = v,
            8 => c.tint = v,
            9 => c.sharpen = v,
            10 => c.vignette = v,
            11 => c.filter = v,
            _ => {}
        }
    }

    /// Начало жеста слайдера: undo-шаг = состояние ДО движения (один жест -
    /// один шаг; нажатие, клик и драг обрабатываются одинаково).
    pub fn begin_color_edit(&mut self) {
        self.push_undo();
    }

    /// Слайдер `field` (0..12): позиция 0..1 → значение параметра.
    pub fn set_color_field(&mut self, field: i32, v: f32) {
        let field = field.clamp(0, 12) as usize;
        let (lo, hi, _) = Self::color_range(field);
        let value = lo + v.clamp(0.0, 1.0) * (hi - lo);
        self.apply_color_value(field, value);
    }

    /// Ручной ввод значения из панели цвета (`field`, `text` - число).
    /// Enter в LineEdit; некорректный ввод игнорируется (поле вернётся к
    /// актуальному значению при следующей синхронизации).
    pub fn set_color_value_text(&mut self, field: i32, text: &str) {
        let Ok(v) = text
            .trim()
            .trim_end_matches('°')
            .replace(',', ".")
            .parse::<f32>()
        else {
            return;
        };
        let field = field.clamp(0, 12) as usize;
        let (lo, hi, _) = Self::color_range(field);
        self.push_undo();
        self.apply_color_value(field, v.clamp(lo, hi));
    }

    /// Двойной клик по слайдеру: сброс ОДНОГО параметра к нейтрали.
    pub fn reset_color_field(&mut self, field: i32) {
        let field = field.clamp(0, 12) as usize;
        let (_, _, def) = Self::color_range(field);
        self.push_undo();
        self.apply_color_value(field, def);
    }

    /// Применить значение параметра (общий хвост слайдера/ввода/сброса).
    fn apply_color_value(&mut self, field: usize, value: f32) {
        if field == 12 {
            let auto = self.ui().is_none_or(|u| u.get_straighten_auto());
            self.pass().set_straighten(value, auto);
        } else {
            let mut c = self.pass().color();
            Self::color_set(&mut c, field, value);
            self.pass().set_color(c);
        }
        self.preset_index = self.detect_preset();
        self.sync_color_sliders();
        self.request_redraw();
    }

    /// Чекбокс «Автообрезка углов» (поворот): один шаг в undo-стеке.
    pub fn set_straighten_auto(&mut self, on: bool) {
        self.push_undo();
        let deg = self.pass().straighten();
        self.pass().set_straighten(deg, on);
        self.sync_color_sliders();
        self.request_redraw();
    }

    /// Кнопка «Сбросить цвет» (только цветокоррекция целиком).
    pub fn reset_color(&mut self) {
        self.push_undo();
        self.pass().set_color(ColorAdjustment::default());
        self.preset_index = 0;
        self.sync_color_sliders();
        self.request_redraw();
    }

    /// Активный пресет по текущим параметрам (0 - Оригинал, −1 - свой).
    fn detect_preset(&self) -> i32 {
        if self.pass().color() == ColorAdjustment::default() {
            0
        } else {
            -1
        }
    }

    // ------------------------- Пресеты / фильтры ----------------------

    /// Пресет цветокоррекции: 0 Оригинал, 1 Ч/Б, 2 Сепия, 3 Контраст,
    /// 4 Тёплая плёнка, 5 Холодный тон, 6 Мягкий (Matte). Один пресет -
    /// один шаг в undo-стеке.
    pub fn apply_preset(&mut self, index: i32) {
        let mut c = ColorAdjustment::default();
        match index.clamp(0, 6) {
            0 => {}
            1 => {
                c.saturation = 0.0;
                c.contrast = 1.08;
            }
            2 => {
                // Сепия: обесцвечивание + классическая матрица (поле filter).
                c.saturation = 0.0;
                c.filter = 0.85;
                c.temperature = 0.1;
            }
            3 => {
                c.contrast = 1.25;
                c.shadows = -0.15;
                c.highlights = -0.1;
            }
            4 => {
                c.temperature = 0.35;
                c.tint = 0.08;
                c.exposure = 0.05;
                c.contrast = 1.05;
                c.saturation = 1.12;
                c.vignette = -0.18;
            }
            5 => {
                c.temperature = -0.35;
                c.tint = -0.06;
                c.contrast = 1.05;
                c.saturation = 0.95;
            }
            _ => {
                // Matte: приподнятые тени, приглушённые света.
                c.brightness = 0.05;
                c.contrast = 0.92;
                c.saturation = 0.9;
                c.shadows = 0.3;
                c.highlights = -0.12;
            }
        }
        self.push_undo();
        self.pass().set_color(c);
        self.preset_index = index.clamp(0, 6);
        self.sync_color_sliders();
        self.request_redraw();
    }

    // -------------------- Копирование коррекций -----------------------

    /// «Копировать коррекцию» (Ctrl+Shift+C): цвет + поворот + пресет.
    /// Буфер живёт в редакторе и переживает смену файла - так настройки
    /// переносятся между фото папки.
    pub fn copy_correction(&mut self) {
        let (color, straighten, straighten_auto) = {
            let pass = self.pass();
            (pass.color(), pass.straighten(), pass.straighten_auto())
        };
        self.clipboard_edit = Some(CorrectionClipboard {
            color,
            straighten,
            straighten_auto,
            preset: self.preset_index,
        });
        if let Some(ui) = self.ui() {
            ui.set_status_text("Коррекция скопирована".into());
        }
    }

    /// «Вставить коррекцию» (Ctrl+Shift+V): применить к текущему фото
    /// (один шаг в undo-стеке).
    pub fn paste_correction(&mut self) {
        let Some(clip) = self.clipboard_edit else {
            if let Some(ui) = self.ui() {
                ui.set_status_text("Буфер коррекций пуст".into());
            }
            return;
        };
        self.push_undo();
        self.pass().set_color(clip.color);
        self.pass()
            .set_straighten(clip.straighten, clip.straighten_auto);
        self.preset_index = clip.preset;
        self.sync_color_sliders();
        self.request_redraw();
        if let Some(ui) = self.ui() {
            ui.set_status_text("Коррекция применена".into());
        }
    }

    // ---------------------------- Пипетка -----------------------------

    /// Включить/выключить режим пипетки (клавиша K / кнопка тулбара).
    pub fn set_eyedropper(&mut self, on: bool) {
        let Some(ui) = self.ui() else { return };
        ui.set_eyedropper_active(on);
        if !on {
            ui.set_eyedropper_hex("".into());
            ui.set_eyedropper_picked(false);
        }
    }

    pub fn eyedropper_active(&self) -> bool {
        self.ui().is_some_and(|u| u.get_eyedropper_active())
    }

    /// Движение мыши в режиме пипетки (`x`,`y` - логические пиксели окна):
    /// живая лупа 7×7 + значения цвета под курсором.
    pub fn eyedropper_move(&mut self, x: f32, y: f32) {
        let Some(ui) = self.ui() else { return };
        if !ui.get_eyedropper_active() {
            return;
        }
        let sf = ui.window().scale_factor();
        // Лупа 7×7 (пиксели с правками, как на экране); вне кадра - не трогаем.
        if let Some(lens) = self.pass().magnifier_at(x * sf, y * sf) {
            ui.set_eyedropper_magnifier(slint::Image::from_rgba8(lens));
        }
        let px = match self.pass().pixel_at(x * sf, y * sf) {
            Some(px) => px,
            None => {
                ui.set_eyedropper_hex("".into());
                return;
            }
        };
        let (r, g, b) = (px[0], px[1], px[2]);
        ui.set_eyedropper_hex(format!("#{r:02X}{g:02X}{b:02X}").into());
        ui.set_eyedropper_rgb(format!("RGB({r}, {g}, {b})").into());
        let (h, s, l) = rgb_to_hsl(r, g, b);
        ui.set_eyedropper_hsl(format!("HSL({h:.0}°, {s:.0}%, {l:.0}%)").into());
        ui.set_eyedropper_swatch(slint::Color::from_rgb_u8(r, g, b));
    }

    /// Клик пипеткой: зафиксировать пиксель и открыть окно выбора формата
    /// (HEX / RGB / RGBA / HSL / GLSL). Копирование - `eyedropper_format_copy`
    /// (main.rs: буфер обмена + тост).
    pub fn eyedropper_pick(&mut self) {
        let Some(ui) = self.ui() else { return };
        let mut hex = ui.get_eyedropper_hex().to_string();
        if hex.is_empty() {
            let (mx, my) = (ui.get_picked_x(), ui.get_picked_y());
            self.eyedropper_move(mx, my);
            hex = ui.get_eyedropper_hex().to_string();
        }
        if hex.is_empty() {
            return;
        }
        let (r, g, b) = match parse_hex_color(&hex) {
            Some((r, g, b)) => (
                (r * 255.0).round() as u8,
                (g * 255.0).round() as u8,
                (b * 255.0).round() as u8,
            ),
            None => return,
        };
        ui.set_picked_hex(hex.clone().into());
        ui.set_picked_rgb(ui.get_eyedropper_rgb());
        ui.set_picked_hsl(ui.get_eyedropper_hsl());
        ui.set_picked_rgba(format!("rgba({r}, {g}, {b}, 1.0)").into());
        ui.set_picked_glsl(
            format!(
                "vec3({:.3}, {:.3}, {:.3})",
                r as f32 / 255.0,
                g as f32 / 255.0,
                b as f32 / 255.0
            )
            .into(),
        );
        ui.set_picked_swatch(ui.get_eyedropper_swatch());
        ui.set_eyedropper_picked(true);
    }

    // ---------------------------- Гистограмма -------------------------

    /// Живая RGB+Luma гистограмма: считается по 256px-миниатюре с текущей
    /// коррекцией (в режиме «До/После» - оригинал). Рендер в slint::Image
    /// через SharedPixelBuffer (256×68). 65 тыс. пикселей вместо 24 МП -
    /// драг слайдеров остаётся плавным.
    fn update_histogram(&mut self) {
        let Some(ui) = self.ui() else { return };
        if !ui.get_color_open() {
            return; // панель закрыта - считать незачем
        }
        let (thumb, color) = if ui.get_compare_active() {
            let Some(orig) = self.original.as_ref() else {
                return;
            };
            let Some(thumb) = orig.img.hist_thumb.clone() else {
                return;
            };
            (thumb, orig.color)
        } else {
            let Some(thumb) = self.pass().hist_thumb() else {
                return;
            };
            (thumb, self.pass().color())
        };
        let Pixels::U8(rgba) = thumb.pixels.as_ref() else {
            return;
        };
        let mut px = rgba.clone();
        color.apply_u8(&mut px, thumb.width, thumb.height);
        let hist = compute_histogram(&px);
        let img = render_histogram(&hist, HIST_W, HIST_H);
        let mut buf =
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(HIST_W as u32, HIST_H as u32);
        for (i, b) in img.as_chunks::<4>().0.iter().enumerate() {
            buf.make_mut_slice()[i] = slint::Rgba8Pixel::new(b[0], b[1], b[2], b[3]);
        }
        ui.set_histogram_image(slint::Image::from_rgba8(buf));
    }

    /// Синхронизировать слайдеры UI с текущим состоянием (undo/reset).
    /// Шкалы линейные: t = (v − lo) / (hi − lo), нейтраль - по таблице.
    fn sync_color_sliders(&mut self) {
        let Some(ui) = self.ui() else { return };
        let c = self.pass().color();
        let lin_pos = |v: f32, lo: f32, hi: f32| -> f32 {
            ((v.clamp(lo, hi) - lo) / (hi - lo)).clamp(0.0, 1.0)
        };
        // (индекс поля, значение) - позиции и подписи собираются циклом.
        let fields: [(usize, f32); 12] = [
            (0, c.brightness),
            (1, c.contrast),
            (2, c.saturation),
            (3, c.gamma),
            (4, c.exposure),
            (5, c.shadows),
            (6, c.highlights),
            (7, c.temperature),
            (8, c.tint),
            (9, c.sharpen),
            (10, c.vignette),
            (11, c.filter),
        ];
        for (field, value) in fields {
            let (lo, hi, _) = Self::color_range(field);
            let pos = lin_pos(value, lo, hi);
            let text = format!("{value:.2}");
            match field {
                0 => {
                    ui.set_color_brightness_slider(pos);
                    ui.set_color_brightness_text(text.into());
                }
                1 => {
                    ui.set_color_contrast_slider(pos);
                    ui.set_color_contrast_text(text.into());
                }
                2 => {
                    ui.set_color_saturation_slider(pos);
                    ui.set_color_saturation_text(text.into());
                }
                3 => {
                    ui.set_color_gamma_slider(pos);
                    ui.set_color_gamma_text(text.into());
                }
                4 => {
                    ui.set_color_exposure_slider(pos);
                    ui.set_color_exposure_text(text.into());
                }
                5 => {
                    ui.set_color_shadows_slider(pos);
                    ui.set_color_shadows_text(text.into());
                }
                6 => {
                    ui.set_color_highlights_slider(pos);
                    ui.set_color_highlights_text(text.into());
                }
                7 => {
                    ui.set_color_temperature_slider(pos);
                    ui.set_color_temperature_text(text.into());
                }
                8 => {
                    ui.set_color_tint_slider(pos);
                    ui.set_color_tint_text(text.into());
                }
                9 => {
                    ui.set_color_sharpen_slider(pos);
                    ui.set_color_sharpen_text(text.into());
                }
                10 => {
                    ui.set_color_vignette_slider(pos);
                    ui.set_color_vignette_text(text.into());
                }
                _ => {
                    ui.set_color_filter_slider(pos);
                    ui.set_color_filter_text(text.into());
                }
            }
        }
        // Поворот (поле 12): подпись в градусах.
        let deg = self.pass().straighten();
        ui.set_color_straighten_slider(lin_pos(deg, -45.0, 45.0));
        ui.set_color_straighten_text(format!("{deg:.1}°").into());
        ui.set_straighten_auto(self.pass().straighten_auto());
        ui.set_preset_index(self.preset_index);
        self.update_histogram();
    }

    // ------------------------------------------------------------------
    // Кроп: режим рамки, пресеты, перетаскивание
    // ------------------------------------------------------------------

    /// Войти в режим кропа: рамка на всё изображение (или применённая).
    ///
    /// Неразрушающий предпросмотр: картинка НЕ меняется на экране (пасс не
    /// трогается) - рамка и затемнение рисуются оверлеем; обрезка происходит
    /// только по «Применить» / Enter.
    pub fn crop_begin(&mut self) {
        let Some(ui) = self.ui() else { return };
        if ui.get_crop_open() {
            return;
        }
        ui.set_color_open(false);
        ui.set_resize_open(false);
        ui.set_save_open(false);
        ui.set_bg_open(false);
        ui.set_crop_open(true);
        ui.set_crop_ratio_index(0);
        self.crop_ratio = None;
        // Снапшот для «Отмена»: вернуть кроп как до входа в режим.
        let snap = self.pass().edit_snapshot();
        self.crop_undo = snap;
        self.drag = CropDrag::None;
        self.drag_rect = None;
        self.sync_crop_ui();
        // Геометрия оверлея требует хотя бы одного отрисованного кадра
        // (display_mapping по последнему viewport): повторяем до успеха.
        self.ensure_overlay_synced();
    }

    /// Гарантировать синхронизацию оверлея кропа: если кадр ещё не
    /// отрисовывался - тикать таймером, пока display_mapping не появится.
    fn ensure_overlay_synced(&mut self) {
        if self.disp_rect_logical().is_some() {
            return;
        }
        let weak = self.weak_self.clone();
        // Два клона: start заимствует первый, замыкание владеет вторым.
        let timer_call = Rc::clone(&self.sync_timer);
        let timer_cb = Rc::clone(&self.sync_timer);
        timer_call.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(120),
            move || {
                let Some(ed) = weak.upgrade() else { return };
                let Ok(mut ed) = ed.try_borrow_mut() else {
                    return;
                };
                if !ed.ui().is_some_and(|u| u.get_crop_open()) {
                    timer_cb.stop();
                    return;
                }
                let ready = ed.disp_rect_logical().is_some();
                if ready {
                    timer_cb.stop();
                }
                ed.sync_crop_ui();
                // Панель ресайза могла открыться до первого кадра: дополняем
                // поля, предзаполненные нулями, реальными размерами.
                ed.sync_resize_fields();
                // Панель сохранения - дефолт формата/имени по снапшоту.
                ed.sync_save_defaults();
            },
        );
    }

    /// Выйти из режима кропа без изменений.
    pub fn crop_cancel(&mut self) {
        self.sync_timer.stop();
        let Some(ui) = self.ui() else { return };
        ui.set_crop_open(false);
        self.drag = CropDrag::None;
        self.drag_rect = None;
        if let Some(snap) = self.crop_undo.take()
            && let Some(mut pass) = self.pass_mut()
        {
            pass.set_crop(snap.crop);
        }
        self.request_redraw();
    }

    /// Применить кроп: рамка (drag_rect либо прежняя) становится отображаемой
    /// областью буфера - единственный момент касания GPU-кропа.
    pub fn crop_apply(&mut self) {
        self.sync_timer.stop();
        let Some(ui) = self.ui() else { return };
        ui.set_crop_open(false);
        self.drag = CropDrag::None;
        let (dw, dh) = self.pass_ref().map(|p| p.display_dims()).unwrap_or((1, 1));
        // Рамка: тянущаяся, либо прежний кроп, либо всё изображение.
        let frame = self.current_drag_rect(dw, dh);
        self.drag_rect = None;
        let rect_u = Rect {
            x: frame.0.round() as u32,
            y: frame.1.round() as u32,
            w: ((frame.2 - frame.0).round() as u32).max(1),
            h: ((frame.3 - frame.1).round() as u32).max(1),
        };
        // Рамка на всё изображение - кропа нет.
        let effective = if rect_u.x == 0 && rect_u.y == 0 && rect_u.w >= dw && rect_u.h >= dh {
            None
        } else {
            Some(rect_u)
        };
        let changed = effective != self.crop_undo.as_ref().and_then(|s| s.crop);
        if let Some(mut pass) = self.pass_mut() {
            pass.set_crop(effective);
        }
        if changed && let Some(snap) = self.crop_undo.take() {
            self.push_snapshot(snap);
        }
        self.crop_undo = None;
        self.request_redraw();
    }

    /// Пресет пропорций: 0 - свободно, 1 - 1:1, 2 - 16:9, 3 - 4:3, 4 - 3:2.
    pub fn crop_preset(&mut self, index: i32) {
        let ratio = match index {
            1 => Some(1.0),
            2 => Some(16.0 / 9.0),
            3 => Some(4.0 / 3.0),
            4 => Some(3.0 / 2.0),
            _ => None,
        };
        self.crop_ratio = ratio;
        if let Some(ui) = self.ui() {
            ui.set_crop_ratio_index(index);
        }
        if let Some(ratio) = ratio {
            // Подогнать текущую рамку под пропорцию: максимальный прямоугольник
            // с этим отношением, вписанный в изображение, по центру рамки.
            // Неразрушающий режим: рамка меняется только в оверлее.
            let (dw, dh) = self.pass().display_dims();
            let (w, h) = ratio_rect(dw, dh, ratio);
            let cur = self.current_drag_rect(dw, dh);
            let cx = (cur.0 + cur.2) / 2.0;
            let cy = (cur.1 + cur.3) / 2.0;
            let rect = clamp_rect(
                cx - w as f32 / 2.0,
                cy - h as f32 / 2.0,
                cx + w as f32 / 2.0,
                cy + h as f32 / 2.0,
                dw as f32,
                dh as f32,
            );
            self.drag_rect = Some(rect);
        }
        self.sync_crop_ui();
    }

    /// Начало перетаскивания (`x`,`y` - логические пиксели окна).
    /// Ручки: 4 угла + 4 середины сторон (всего 8).
    pub fn crop_drag_start(&mut self, x: f32, y: f32) {
        let Some((ix, iy)) = self.image_pt(x, y) else {
            return;
        };
        let (dw, dh) = self.pass().display_dims();
        let rect = self.current_drag_rect(dw, dh);
        let scale = self.image_scale().max(f32::EPSILON);
        let sf = self.ui().map_or(1.0, |u| u.window().scale_factor());
        let handle_img = HANDLE_RADIUS_LOG * sf / scale;

        let (x0, y0, x1, y1) = rect;
        let (mx, my) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let handles = [
            (x0, y0, CropHandle::TL),
            (x1, y0, CropHandle::TR),
            (x0, y1, CropHandle::BL),
            (x1, y1, CropHandle::BR),
            (mx, y0, CropHandle::Top),
            (mx, y1, CropHandle::Bottom),
            (x0, my, CropHandle::Left),
            (x1, my, CropHandle::Right),
        ];
        for (hx, hy, handle) in handles {
            let dx = ix - hx;
            let dy = iy - hy;
            if dx * dx + dy * dy <= handle_img * handle_img {
                self.drag = CropDrag::Resize {
                    start_rect: rect,
                    handle,
                    start_pt: (ix, iy),
                };
                return;
            }
        }

        // Внутри рамки - перемещение; снаружи - ничего.
        self.drag = if ix >= x0 && ix <= x1 && iy >= y0 && iy <= y1 {
            CropDrag::Move {
                start_rect: rect,
                start_pt: (ix, iy),
            }
        } else {
            CropDrag::None
        };
    }

    /// Перемещение при перетаскивании (`x`,`y` - логические пиксели окна).
    ///
    /// Неразрушающий кроп: меняется ТОЛЬКО рамка оверлея (drag_rect + UI),
    /// пиксели/GPU-кроп не трогаются до «Применить».
    pub fn crop_drag_move(&mut self, x: f32, y: f32) {
        let Some((ix, iy)) = self.image_pt(x, y) else {
            return;
        };
        let (dw, dh) = self.pass().display_dims();
        let (max_w, max_h) = (dw as f32, dh as f32);

        const MIN_SIZE: f32 = 16.0;

        match self.drag {
            CropDrag::Move {
                start_rect,
                start_pt,
            } => {
                let (w, h) = (start_rect.2 - start_rect.0, start_rect.3 - start_rect.1);
                let dx = ix - start_pt.0;
                let dy = iy - start_pt.1;
                let x0 = (start_rect.0 + dx).clamp(0.0, (max_w - w).max(0.0));
                let y0 = (start_rect.1 + dy).clamp(0.0, (max_h - h).max(0.0));
                self.drag_rect = Some((x0, y0, x0 + w, y0 + h));
            }
            CropDrag::Resize {
                start_rect, handle, ..
            } => {
                let (mut x0, mut y0, mut x1, mut y1) = start_rect;
                match handle {
                    CropHandle::TL => {
                        let ax = start_rect.2;
                        let ay = start_rect.3;
                        if let Some(r) = self.crop_ratio {
                            let rect = enforce_ratio(ix, iy, ax, ay, Some(r), max_w, max_h);
                            x0 = rect.0.min(ax - MIN_SIZE);
                            y0 = rect.1.min(ay - MIN_SIZE);
                            x1 = ax;
                            y1 = ay;
                        } else {
                            x0 = ix.clamp(0.0, (ax - MIN_SIZE).max(0.0));
                            y0 = iy.clamp(0.0, (ay - MIN_SIZE).max(0.0));
                        }
                    }
                    CropHandle::TR => {
                        let ax = start_rect.0;
                        let ay = start_rect.3;
                        if let Some(r) = self.crop_ratio {
                            let rect = enforce_ratio(ix, iy, ax, ay, Some(r), max_w, max_h);
                            x0 = ax;
                            y0 = rect.1.min(ay - MIN_SIZE);
                            x1 = rect.2.max(ax + MIN_SIZE);
                            y1 = ay;
                        } else {
                            x1 = ix.clamp((ax + MIN_SIZE).min(max_w), max_w);
                            y0 = iy.clamp(0.0, (ay - MIN_SIZE).max(0.0));
                        }
                    }
                    CropHandle::BL => {
                        let ax = start_rect.2;
                        let ay = start_rect.1;
                        if let Some(r) = self.crop_ratio {
                            let rect = enforce_ratio(ix, iy, ax, ay, Some(r), max_w, max_h);
                            x0 = rect.0.min(ax - MIN_SIZE);
                            y0 = ay;
                            x1 = ax;
                            y1 = rect.3.max(ay + MIN_SIZE);
                        } else {
                            x0 = ix.clamp(0.0, (ax - MIN_SIZE).max(0.0));
                            y1 = iy.clamp((ay + MIN_SIZE).min(max_h), max_h);
                        }
                    }
                    CropHandle::BR => {
                        let ax = start_rect.0;
                        let ay = start_rect.1;
                        if let Some(r) = self.crop_ratio {
                            let rect = enforce_ratio(ix, iy, ax, ay, Some(r), max_w, max_h);
                            x0 = ax;
                            y0 = ay;
                            x1 = rect.2.max(ax + MIN_SIZE);
                            y1 = rect.3.max(ay + MIN_SIZE);
                        } else {
                            x1 = ix.clamp((ax + MIN_SIZE).min(max_w), max_w);
                            y1 = iy.clamp((ay + MIN_SIZE).min(max_h), max_h);
                        }
                    }
                    CropHandle::Top => {
                        let ay = start_rect.3;
                        y0 = iy.clamp(0.0, (ay - MIN_SIZE).max(0.0));
                        if let Some(r) = self.crop_ratio {
                            let h = ay - y0;
                            let w = (h * r).min(max_w);
                            let mx = (start_rect.0 + start_rect.2) / 2.0;
                            x0 = (mx - w / 2.0).clamp(0.0, max_w - w);
                            x1 = x0 + w;
                        }
                    }
                    CropHandle::Bottom => {
                        let ay = start_rect.1;
                        y1 = iy.clamp((ay + MIN_SIZE).min(max_h), max_h);
                        if let Some(r) = self.crop_ratio {
                            let h = y1 - ay;
                            let w = (h * r).min(max_w);
                            let mx = (start_rect.0 + start_rect.2) / 2.0;
                            x0 = (mx - w / 2.0).clamp(0.0, max_w - w);
                            x1 = x0 + w;
                        }
                    }
                    CropHandle::Left => {
                        let ax = start_rect.2;
                        x0 = ix.clamp(0.0, (ax - MIN_SIZE).max(0.0));
                        if let Some(r) = self.crop_ratio {
                            let w = ax - x0;
                            let h = (w / r).min(max_h);
                            let my = (start_rect.1 + start_rect.3) / 2.0;
                            y0 = (my - h / 2.0).clamp(0.0, max_h - h);
                            y1 = y0 + h;
                        }
                    }
                    CropHandle::Right => {
                        let ax = start_rect.0;
                        x1 = ix.clamp((ax + MIN_SIZE).min(max_w), max_w);
                        if let Some(r) = self.crop_ratio {
                            let w = x1 - ax;
                            let h = (w / r).min(max_h);
                            let my = (start_rect.1 + start_rect.3) / 2.0;
                            y0 = (my - h / 2.0).clamp(0.0, max_h - h);
                            y1 = y0 + h;
                        }
                    }
                }
                self.drag_rect = Some((x0, y0, x1, y1));
            }
            CropDrag::None => return,
        }
        self.sync_crop_ui();
    }

    /// Конец перетаскивания (рамка остаётся в оверлее до «Применить»).
    pub fn crop_drag_end(&mut self) {
        self.drag = CropDrag::None;
    }

    /// Рамка кропа (float, ориентированное пространство): тянется - drag_rect,
    /// иначе применённый кроп, иначе всё изображение.
    fn current_drag_rect(&self, dw: u32, dh: u32) -> (f32, f32, f32, f32) {
        if let Some(r) = self.drag_rect {
            return r;
        }
        if let Some(pass) = self.pass_ref()
            && let Some(r) = pass.crop().map(|r| {
                (
                    r.x as f32,
                    r.y as f32,
                    (r.x + r.w) as f32,
                    (r.y + r.h) as f32,
                )
            })
        {
            return r;
        }
        (0.0, 0.0, dw as f32, dh as f32)
    }

    /// Прямоугольник отображаемой области в логических пикселях окна
    /// (x, y, w, h, масштаб физ./пиксель изображения).
    fn disp_rect_logical(&self) -> Option<(f32, f32, f32, f32, f32)> {
        let ui = self.ui()?;
        let pass = self.pass_ref()?;
        let (dx, dy, scale) = pass.display_mapping()?;
        let sf = ui.window().scale_factor();
        let (dw, dh) = pass.display_dims();
        Some((
            dx / sf,
            dy / sf,
            dw as f32 * scale / sf,
            dh as f32 * scale / sf,
            scale / sf,
        ))
    }

    /// Точка изображения (float-пиксели отображаемой области) по логическим
    /// координатам окна. Учитывает зум/пан, произвольный поворот, зум
    /// автообрезки и кроп - полная инверсия GPU-маппинга.
    fn image_pt(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let ui = self.ui()?;
        let sf = ui.window().scale_factor();
        let pass = self.pass_ref()?;
        pass.window_to_image(x * sf, y * sf)
    }

    /// Масштаб отображения: физических пикселей окна на пиксель изображения
    /// (с учётом зума автообрезки - им живёт crop-оверлей).
    fn image_scale(&self) -> f32 {
        self.pass_ref().map_or(1.0, |p| {
            p.display_mapping().map_or(1.0, |(_, _, s)| s) * p.auto_crop_zoom()
        })
    }

    /// Обновить геометрию crop-оверлея в UI (логические пиксели окна).
    /// Рамка: тянущаяся (drag_rect) → иначе применённый кроп → иначе вся
    /// картинка (неразрушающий предпросмотр не трогает пасс).
    ///
    /// При произвольном повороте вся группа (затемнение, сетка, рамка, ручки)
    /// живёт в повёрнутом контейнере `crop-rot-*`: он охватывает изображение
    /// с зумом автообрезки (k), а координаты рамки считаются относительно
    /// него - оверлей вращается вместе с картинкой.
    fn sync_crop_ui(&mut self) {
        let Some(ui) = self.ui() else { return };
        if !ui.get_crop_open() {
            return;
        }
        let Some((x, y, w, h, ls)) = self.disp_rect_logical() else {
            ui.set_crop_size_text(String::new().into());
            return;
        };
        ui.set_crop_img_x(x);
        ui.set_crop_img_y(y);
        ui.set_crop_img_w(w);
        ui.set_crop_img_h(h);

        let Some(pass) = self.pass_ref() else { return };
        let k = pass.auto_crop_zoom();
        let (rw, rh) = (w * k, h * k);
        let (rx, ry) = (x + (w - rw) / 2.0, y + (h - rh) / 2.0);
        ui.set_crop_rot_x(rx);
        ui.set_crop_rot_y(ry);
        ui.set_crop_rot_w(rw);
        ui.set_crop_rot_h(rh);
        ui.set_straighten_angle(pass.straighten());

        let (dw, dh) = pass.display_dims();
        let frame = self.current_drag_rect(dw, dh);
        let (cx, cy) = pass.crop_origin();
        drop(pass);

        // Рамка относительно повёрнутого контейнера (центрированный зум k).
        ui.set_crop_rect_x((frame.0 - cx - dw as f32 / 2.0) * ls * k + rw / 2.0);
        ui.set_crop_rect_y((frame.1 - cy - dh as f32 / 2.0) * ls * k + rh / 2.0);
        ui.set_crop_rect_w((frame.2 - frame.0) * ls * k);
        ui.set_crop_rect_h((frame.3 - frame.1) * ls * k);

        let fw = (frame.2 - frame.0).round().max(1.0) as u32;
        let fh = (frame.3 - frame.1).round().max(1.0) as u32;
        ui.set_crop_size_text(format!("{fw} × {fh}").into());
    }

    // ------------------------------------------------------------------
    // Ресайз
    // ------------------------------------------------------------------

    /// Открыть панель ресайза: поля предзаполнены текущими размерами.
    pub fn resize_begin(&mut self) {
        let Some(ui) = self.ui() else { return };
        if ui.get_resize_open() {
            return;
        }
        ui.set_crop_open(false);
        ui.set_save_open(false);
        let (dw, dh) = self.pass().display_dims();
        ui.set_resize_w_text(dw.to_string().into());
        ui.set_resize_h_text(dh.to_string().into());
        ui.set_resize_method_index(ResizeMethod::default() as u8 as i32);
        ui.set_resize_lock(true);
        ui.set_resize_open(true);
        // Панель могла открыться до первого кадра (dims == 0): повторяем
        // заполнение полей до появления viewport.
        self.ensure_overlay_synced();
    }

    /// Дозаполнить поля ресайза, оставшиеся нулями из-за отсутствия кадра
    /// на момент открытия панели (пользовательский ввод не перетирается:
    /// заменяются только пустые и нулевые значения).
    fn sync_resize_fields(&mut self) {
        let Some(ui) = self.ui() else { return };
        if !ui.get_resize_open() {
            return;
        }
        let (dw, dh) = self.pass().display_dims();
        if dw == 0 || dh == 0 {
            return;
        }
        let empty_or_zero = |s: &str| s.trim().is_empty() || s.trim().parse::<u32>() == Ok(0);
        if empty_or_zero(&ui.get_resize_w_text()) {
            ui.set_resize_w_text(dw.to_string().into());
        }
        if empty_or_zero(&ui.get_resize_h_text()) {
            ui.set_resize_h_text(dh.to_string().into());
        }
    }

    /// Ресайз с сохранением пропорций при изменении одного из полей.
    pub fn resize_field_changed(&mut self, is_width: bool) {
        let Some(ui) = self.ui() else { return };
        if !ui.get_resize_lock() {
            return;
        }
        let (dw, dh) = self.pass().display_dims();
        if dw == 0 || dh == 0 {
            return;
        }
        let w_text = ui.get_resize_w_text().to_string();
        let h_text = ui.get_resize_h_text().to_string();
        if is_width {
            if let Ok(w) = w_text.trim().parse::<u32>() {
                let h = ((w as f64 / dw as f64) * dh as f64).round() as u32;
                ui.set_resize_h_text(h.to_string().into());
            }
        } else if let Ok(h) = h_text.trim().parse::<u32>() {
            let w = ((h as f64 / dh as f64) * dw as f64).round() as u32;
            ui.set_resize_w_text(w.to_string().into());
        }
    }

    /// Кнопка процента: пересчитать размеры и заполнить поля.
    pub fn resize_percent(&mut self, percent: i32) {
        let Some(ui) = self.ui() else { return };
        let (dw, dh) = self.pass().display_dims();
        let w = ((dw as f64 * percent as f64 / 100.0).round() as u32).max(1);
        let h = ((dh as f64 * percent as f64 / 100.0).round() as u32).max(1);
        ui.set_resize_w_text(w.to_string().into());
        ui.set_resize_h_text(h.to_string().into());
    }

    /// Применить ресайз: кроп выпекается в буфер, пиксели масштабируются
    /// выбранным методом в рабочем потоке.
    pub fn resize_apply(&mut self) {
        let Some(ui) = self.ui() else { return };
        ui.set_resize_open(false);
        let Ok(dst_w) = ui.get_resize_w_text().trim().parse::<u32>() else {
            ui.set_status_text("Ресайз: некорректная ширина".into());
            return;
        };
        let Ok(dst_h) = ui.get_resize_h_text().trim().parse::<u32>() else {
            ui.set_status_text("Ресайз: некорректная высота".into());
            return;
        };
        let method = match ui.get_resize_method_index().clamp(0, 2) {
            0 => ResizeMethod::Bilinear,
            1 => ResizeMethod::Bicubic,
            _ => ResizeMethod::Lanczos3,
        };
        self.push_undo();
        self.spawn_resize(dst_w, dst_h, method);
    }

    pub fn resize_cancel(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_resize_open(false);
        }
    }

    // ------------------------------------------------------------------
    // Сохранение (экспорт)
    // ------------------------------------------------------------------

    /// Открыть панель сохранения (Ctrl+S): формат по умолчанию - исходный.
    pub fn save_begin(&mut self) {
        let Some(ui) = self.ui() else { return };
        if ui.get_save_open() {
            return;
        }
        ui.set_crop_open(false);
        ui.set_resize_open(false);
        ui.set_save_quality(90);
        ui.set_save_open(true);
        self.save_format_touched = false;
        self.sync_save_defaults();
        // Превью итогового разрешения (кроп учтён - он применяется при экспорте).
        if let Some(snap) = self.pass().edit_snapshot() {
            let (w, h) = snap
                .crop
                .map_or((snap.img.width, snap.img.height), |r| (r.w, r.h));
            ui.set_save_size_text(format!("{w} × {h} px").into());
        }
        // Панель могла открыться до первого кадра (снапшот пуст): дефолт
        // формата доустанавливается retry-тиком.
        self.ensure_overlay_synced();
    }

    /// Пользователь выбрал формат вручную: запоминаем и синхронизируем
    /// расширение имени файла по умолчанию.
    pub fn save_format_changed(&mut self, index: i32) {
        self.save_format_touched = true;
        let format = match index.clamp(0, 3) {
            0 => ExportFormat::Png,
            1 => ExportFormat::Jpeg,
            2 => ExportFormat::Webp,
            _ => ExportFormat::Bmp,
        };
        if let Some(ui) = self.ui() {
            ui.set_save_file_name(self.default_save_name(format).into());
        }
    }

    /// Дефолт формата сохранения по формату исходного файла (если он ещё
    /// известен и пользователь не выбирал формат сам).
    fn sync_save_defaults(&mut self) {
        let Some(ui) = self.ui() else { return };
        if !ui.get_save_open() || self.save_format_touched {
            return;
        }
        let Some(info) = self.pass().info_snapshot() else {
            return;
        };
        let fmt = ExportFormat::from_extension(&info.format.to_lowercase()).unwrap_or_default();
        ui.set_save_format_index(match fmt {
            ExportFormat::Png => 0,
            ExportFormat::Jpeg => 1,
            ExportFormat::Webp => 2,
            ExportFormat::Bmp => 3,
        });
        ui.set_save_file_name(self.default_save_name(fmt).into());
    }

    /// Имя файла по умолчанию: стем пути текущего буфера + расширение формата.
    fn default_save_name(&self, format: ExportFormat) -> String {
        let base = self
            .pass()
            .edit_snapshot()
            .and_then(|s| {
                std::path::Path::new(&s.img.path)
                    .file_stem()
                    .and_then(|n| n.to_str().map(str::to_string))
            })
            .unwrap_or_else(|| "image".into());
        format!("{base}.{}", format.extension())
    }

    /// «Сохранить» (Ctrl+S): записать правки в ТЕКУЩИЙ файл в его исходном
    /// формате (подтверждение перезаписи - со стороны UI/main.rs).
    /// После успешной записи признак несохранённых изменений сбрасывается.
    pub fn save_direct(&mut self) {
        let Some(snap) = self.pass().edit_snapshot() else {
            return;
        };
        let path = std::path::PathBuf::from(&snap.img.path);
        if !path.is_absolute() {
            return; // обложка/тестовый декод - некуда сохранять
        }
        // Исходный формат: по расширению файла; неизвестное - PNG.
        let format = path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(ExportFormat::from_extension)
            .unwrap_or_default();
        let quality = 92u8;
        self.save_in_place = true;
        self.export_to(path, format, quality);
    }

    /// Копировать текущее изображение (с применёнными правками) в буфер
    /// обмена как PNG (Ctrl+C). Экспорт - в рабочем потоке; результат -
    /// через poll_results (тост «Изображение скопировано»).
    pub fn copy_image_to_clipboard(&mut self) {
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        let (crop, color) = (snap.crop, snap.color);
        let (straighten, straighten_auto) = (snap.straighten, snap.straighten_auto);
        let tx = self.result_tx.clone();
        self.start_task();
        std::thread::spawn(move || {
            let pixels = match snap.img.ensure_cpu_pixels() {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(target: "app", error = %e, "не удалось получить пиксели для буфера обмена");
                    return;
                }
            };
            let (w, h) = (snap.img.width, snap.img.height);
            let img = export_pixels(
                &pixels,
                w,
                h,
                Orientation::default(),
                crop,
                color,
                ExportFormat::Png,
                90,
                straighten,
                straighten_auto,
            )
            .and_then(|png| {
                if crate::clipboard::copy_image_png(&png) {
                    Ok(DecodedImage {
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
                        ..DecodedImage::default()
                    })
                } else {
                    Err(anyhow::anyhow!("нет wl-copy/xclip в PATH"))
                }
            });
            let _ = tx.send(EditResult {
                task: EditTask::CopyImage,
                img,
                crop: None,
            });
        });
    }

    /// Сброс признака несохранённых изменений (`*` у имени в шапке) -
    /// вызывается после успешного «Сохранить» (Ctrl+S).
    pub fn clear_edited(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_edited(false);
        }
    }

    /// Снимок коррекции для пакетной обработки: текущие правки, а при их
    /// отсутствии - скопированная коррекция (Ctrl+Shift+C).
    pub fn batch_correction(&self) -> Option<crate::batch::BatchCorrection> {
        if let Some(s) = self.pass().edit_snapshot() {
            return Some(crate::batch::BatchCorrection {
                color: s.color,
                straighten: s.straighten,
                straighten_auto: s.straighten_auto,
            });
        }
        self.clipboard_edit.map(|c| crate::batch::BatchCorrection {
            color: c.color,
            straighten: c.straighten,
            straighten_auto: c.straighten_auto,
        })
    }

    /// Файл переименован на диске (F2): обновить путь во всех снапшотах
    /// редактора и в буфере пасса (правки и вид не сбрасываются).
    pub fn rename_current_display(&mut self, new_path: &std::path::Path) {
        let s = new_path.display().to_string();
        self.pass().update_path(&s);
        for snap in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            snap.img.path = s.clone();
        }
        if let Some(o) = self.original.as_mut() {
            o.img.path = s.clone();
        }
        if let Some(c) = self.crop_undo.as_mut() {
            c.img.path = s.clone();
        }
        if let Some(c) = self.compare_saved.as_mut() {
            c.img.path = s.clone();
        }
    }

    pub fn save_cancel(&mut self) {
        if let Some(ui) = self.ui() {
            ui.set_save_open(false);
        }
    }

    /// «Сохранить как…»: системный диалог (ленивый, как для открытия) и
    /// экспорт в рабочем потоке.
    pub fn save_apply(&mut self, format_index: i32, quality: i32) {
        let Some(ui) = self.ui() else { return };
        ui.set_save_open(false);
        let format = match format_index.clamp(0, 3) {
            0 => ExportFormat::Png,
            1 => ExportFormat::Jpeg,
            2 => ExportFormat::Webp,
            _ => ExportFormat::Bmp,
        };
        let quality = quality.clamp(1, 100) as u8;

        if self.pass().edit_snapshot().is_none() {
            return;
        }
        // Стартовое имя: имя файла + расширение выбранного формата.
        let default_name = self.default_save_name(format);
        let Some(path) = crate::dialog::save_file(
            "Сохранить изображение как…",
            &[
                ("PNG", &["png"]),
                ("JPEG", &["jpg", "jpeg"]),
                ("WebP", &["webp"]),
                ("BMP", &["bmp"]),
            ],
            &default_name,
        ) else {
            tracing::info!(target: "app", "диалог сохранения отменён");
            return;
        };
        // Выбранный формат важнее расширения в имени файла.
        let path = with_extension(path, format.extension());
        self.export_to(path, format, quality);
    }

    /// Экспорт в указанный путь (общий путь save_apply и диагностики).
    fn export_to(&mut self, path: std::path::PathBuf, format: ExportFormat, quality: u8) {
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        tracing::info!(target: "app", path = %path.display(), format = ?format, quality, "экспорт изображения");

        let (crop, color) = (snap.crop, snap.color);
        // Поворот/резкость применяются тем же конвейером, что и GPU-просмотр.
        let (straighten, straighten_auto) = (snap.straighten, snap.straighten_auto);
        let tx = self.result_tx.clone();
        self.start_task();
        std::thread::spawn(move || {
            let pixels = match snap.img.ensure_cpu_pixels() {
                Ok(p) => p,
                Err(e) => {
                    let _ = tx.send(EditResult {
                        task: EditTask::Export,
                        img: Err(e),
                        crop: None,
                    });
                    return;
                }
            };
            let (w, h) = (snap.img.width, snap.img.height);
            let img = export_pixels(
                &pixels, w, h, Orientation::default(), crop, color, format, quality,
                straighten, straighten_auto,
            )
                .and_then(|data| {
                    std::fs::write(&path, &data)?;
                    tracing::info!(target: "app", path = %path.display(), bytes = data.len(), "изображение сохранено");
                    Ok(DecodedImage {
                        path: path.display().to_string(),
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
                        ..DecodedImage::default()
                    })
                });
            let _ = tx.send(EditResult {
                task: EditTask::Export,
                img,
                crop: None,
            });
        });
    }

    // ------------------------------------------------------------------
    // Диагностика (env-хуки, как KOMA_PANEL/KOMA_SUB_MODE)
    // ------------------------------------------------------------------

    /// Применить цепочку правок по спецификации KOMA_EDIT:
    /// `rot90|rot180|rot270|fliph|flipv|crop=x,y,w,h|color=b,c,s,g`,
    /// разделитель `;`. Для автоматической проверки трансформаций.
    /// Кроп/цвет применяются ДО поворотов: результат bake несёт кроп из
    /// снапшота на момент запуска воркера - иначе он перезапишет поздний кроп.
    pub fn apply_diag_edits(&mut self, spec: &str) {
        let tokens: Vec<&str> = spec.split(';').collect();
        let is_transform = |t: &&str| t.starts_with("rot") || t.starts_with("flip");
        for token in tokens.iter().filter(|t| !is_transform(t)) {
            self.apply_diag_token(token.trim());
        }
        for token in tokens.iter().filter(|t| is_transform(t)) {
            self.apply_diag_token(token.trim());
        }
    }

    fn apply_diag_token(&mut self, token: &str) {
        let token = token.trim();
        if token.is_empty() {
            return;
        }
        match token {
            "rot90" => self.transform(Orientation::rotated_cw),
            "rot180" => self.transform(Orientation::rotated_180),
            "rot270" => self.transform(Orientation::rotated_ccw),
            "fliph" => self.transform(Orientation::flipped_horizontally),
            "flipv" => self.transform(Orientation::flipped_vertically),
            _ => {
                if let Some(rest) = token.strip_prefix("crop=") {
                    let nums: Vec<u32> = rest
                        .split(',')
                        .filter_map(|s| s.trim().parse().ok())
                        .collect();
                    if nums.len() == 4 && nums[2] > 0 && nums[3] > 0 {
                        self.pass()
                            .set_crop(Some(Rect::new(nums[0], nums[1], nums[2], nums[3])));
                        self.sync_crop_ui();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("vig=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.vignette = v.clamp(-1.0, 1.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("exposure=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.exposure = v.clamp(-3.0, 3.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("shadows=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.shadows = v.clamp(-1.0, 1.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("highlights=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.highlights = v.clamp(-1.0, 1.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("temperature=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.temperature = v.clamp(-1.0, 1.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("tint=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.tint = v.clamp(-1.0, 1.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("sharpen=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.sharpen = v.clamp(0.0, 2.0);
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("filter=") {
                    if let Ok(v) = rest.trim().parse::<f32>() {
                        let mut c = self.pass().color();
                        c.filter = v.clamp(0.0, 1.0);
                        c.saturation = 0.0;
                        self.pass().set_color(c);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("straighten=") {
                    if let Ok(deg) = rest.trim().parse::<f32>() {
                        let auto = self.pass().straighten_auto();
                        self.pass().set_straighten(deg.clamp(-45.0, 45.0), auto);
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else if let Some(rest) = token.strip_prefix("color=") {
                    let nums: Vec<f32> = rest
                        .split(',')
                        .filter_map(|s| s.trim().parse().ok())
                        .collect();
                    if nums.len() == 4 {
                        self.pass().set_color(ColorAdjustment {
                            brightness: nums[0],
                            contrast: nums[1],
                            saturation: nums[2],
                            gamma: nums[3],
                            ..Default::default()
                        });
                        self.sync_color_sliders();
                        self.request_redraw();
                    }
                } else {
                    tracing::warn!(target: "app", token, "KOMA_EDIT: неизвестный токен");
                }
            }
        }
    }

    /// Диагностический экспорт без диалога (KOMA_EXPORT=путь:png:90).
    /// Готовность: снапшот есть и все воркеры (bake-повороты) завершились -
    /// иначе экспорт снял бы не запечённый буфер.
    pub fn ready_for_export(&self) -> bool {
        self.tasks == 0
            && self.pending_orient.is_none()
            && self.in_flight_target.is_none()
            && self.pass().edit_snapshot().is_some()
    }

    pub fn export_diag(&mut self, path: std::path::PathBuf, format: ExportFormat, quality: u8) {
        self.export_to(path, format, quality);
    }

    // ------------------------------------------------------------------
    // Воркеры и результаты
    // ------------------------------------------------------------------

    fn start_task(&mut self) {
        self.tasks += 1;
        if let Some(ui) = self.ui() {
            ui.set_edit_busy(true);
        }
        // Poll-таймер результатов воркеров: Repeating 60 мс, останавливается
        // в poll_results() при отсутствии задач.
        let weak = self.weak_self.clone();
        // Два клона: start заимствует первый, замыкание владеет вторым.
        let timer_call = Rc::clone(&self.poll_timer);
        let timer_cb = Rc::clone(&self.poll_timer);
        timer_call.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(60),
            move || {
                if let Some(ed) = weak.upgrade() {
                    ed.borrow_mut().poll_results(&timer_cb);
                }
            },
        );
    }

    /// Ресайз в рабочем потоке: кроп (в буферное пространство) + масштаб.
    fn spawn_resize(&mut self, dst_w: u32, dst_h: u32, method: ResizeMethod) {
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        let crop = snap.crop;
        let (hdr, path, format, bit_depth, meta) = (
            snap.img.hdr,
            snap.img.path.clone(),
            snap.img.format.clone(),
            snap.img.bit_depth,
            snap.img.meta.clone(),
        );
        // Буфер всегда хранится в отображаемом пространстве (ориентация
        // выпекается при каждом повороте) - целевые размеры 1:1.
        let (bw, bh) = (dst_w, dst_h);
        let tx = self.result_tx.clone();
        self.start_task();
        std::thread::spawn(move || {
            let pixels = match snap.img.ensure_cpu_pixels() {
                Ok(p) => p,
                Err(e) => {
                    let _ = tx.send(EditResult {
                        task: EditTask::Resize,
                        img: Err(e),
                        crop: None,
                    });
                    return;
                }
            };
            let (w, h) = (snap.img.width, snap.img.height);
            let img = make_decoded(
                || {
                    let resized = match crop {
                        Some(rect) => {
                            let cropped = crop_pixels(&pixels, w, rect);
                            resize_pixels(&cropped, rect.w, rect.h, bw, bh, method)?
                        }
                        None => resize_pixels(&pixels, w, h, bw, bh, method)?,
                    };
                    Ok((resized, bw, bh))
                },
                path,
                hdr,
                0,
                format,
                bit_depth,
                Vec::new(),
                meta,
            );
            let _ = tx.send(EditResult {
                task: EditTask::Resize,
                img,
                crop: None,
            });
        });
    }

    /// Выпекание ориентации в буфер в рабочем потоке (точная перестановка).
    /// Кроп преобразуется вместе с буфером - видимая область не меняется.
    fn spawn_bake(&mut self, target: Orientation) {
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        let crop = snap.crop;
        let (hdr, path, format, bit_depth, file_size, exif, meta) = (
            snap.img.hdr,
            snap.img.path.clone(),
            snap.img.format.clone(),
            snap.img.bit_depth,
            snap.img.file_size,
            snap.img.exif.clone(),
            snap.img.meta.clone(),
        );
        let tx = self.result_tx.clone();
        self.start_task();
        std::thread::spawn(move || {
            let pixels = match snap.img.ensure_cpu_pixels() {
                Ok(p) => p,
                Err(e) => {
                    let _ = tx.send(EditResult {
                        task: EditTask::BakeOrientation(target),
                        img: Err(e),
                        crop: None,
                    });
                    return;
                }
            };
            let (w, h) = (snap.img.width, snap.img.height);
            let crop_new = crop.map(|r| target.map_rect(r, w, h));
            let img = make_decoded(
                || {
                    let baked = target.bake_pixels(&pixels, w, h);
                    let (bw, bh) = target.dims(w, h);
                    Ok((baked, bw, bh))
                },
                path,
                hdr,
                file_size,
                format,
                bit_depth,
                exif,
                meta,
            );
            let _ = tx.send(EditResult {
                task: EditTask::BakeOrientation(target),
                img,
                crop: crop_new,
            });
        });
    }

    /// Применение результатов воркеров (UI-поток, poll-таймер).
    fn poll_results(&mut self, timer: &Rc<slint::Timer>) {
        let mut results = Vec::new();
        while let Ok(res) = self.result_rx.try_recv() {
            results.push(res);
        }
        if results.is_empty() {
            if self.tasks == 0 {
                timer.stop();
            }
            return;
        }
        let mut any_redraw = false;
        for res in results {
            self.tasks = self.tasks.saturating_sub(1);
            let redraw = match res.task {
                EditTask::Resize => match res.img {
                    Ok(img) => {
                        self.pass().set_crop(None);
                        self.pass().set_edited(img);
                        self.pass().set_fit_mode(FitMode::Fit);
                        true
                    }
                    Err(err) => {
                        tracing::error!(target: "app", error = %err, "ресайз не удался");
                        self.report_error("Ресайз", err);
                        false
                    }
                },
                EditTask::BakeOrientation(_) => match res.img {
                    Ok(img) => {
                        // Буфер теперь содержит выпеченную цель.
                        if let Some(target) = self.in_flight_target.take() {
                            self.buffer_orient = target;
                        }
                        self.pass().set_crop(res.crop);
                        self.pass().set_edited(img);
                        self.pass().set_fit_mode(FitMode::Fit);
                        true
                    }
                    Err(err) => {
                        tracing::error!(target: "app", error = %err, "выпекание ориентации не удалось");
                        self.report_error("Поворот", err);
                        false
                    }
                },
                EditTask::Export => match res.img {
                    Ok(img) => {
                        // «Сохранить» (Ctrl+S): перезапись текущего файла
                        // удалась - признак несохранённых изменений снят.
                        if self.save_in_place {
                            self.save_in_place = false;
                            self.clear_edited();
                        }
                        if let Some(ui) = self.ui() {
                            ui.set_status_text(format!("Сохранено: {}", img.path).into());
                        }
                        false
                    }
                    Err(err) => {
                        self.save_in_place = false;
                        tracing::error!(target: "app", error = %err, "экспорт не удался");
                        self.report_error("Сохранение", err);
                        false
                    }
                },
                EditTask::CopyImage => match res.img {
                    Ok(_) => {
                        if let Some(ui) = self.ui() {
                            ui.set_toast("Изображение скопировано".into());
                        }
                        false
                    }
                    Err(err) => {
                        tracing::error!(target: "app", error = %err, "копирование изображения не удалось");
                        self.report_error("Копирование", err);
                        false
                    }
                },
            };
            if redraw {
                any_redraw = true;
                if let Some(ui) = self.ui() {
                    ui.set_fit_state(FitMode::Fit as u8 as i32);
                }
            }
        }
        // Коалесцированные повороты: очередь пуста - запустить накопленное.
        if self.tasks == 0 {
            self.flush_pending_orient();
        }
        if let Some(ui) = self.ui() {
            ui.set_edit_busy(self.tasks > 0);
            if self.tasks == 0 {
                timer.stop();
            }
            if any_redraw {
                ui.window().request_redraw();
            }
        }
        self.sync_crop_ui();
    }

    fn report_error(&self, what: &str, err: anyhow::Error) {
        if let Some(ui) = self.ui() {
            ui.set_status_text(format!("{what}: {err}").into());
        }
    }
}

/// Максимальный прямоугольник пропорции `ratio`, вписанный в `w × h`.
fn ratio_rect(w: u32, h: u32, ratio: f32) -> (u32, u32) {
    let (wf, hf) = (w as f32, h as f32);
    if wf / hf > ratio {
        ((hf * ratio).round() as u32, h)
    } else {
        (w, (wf / ratio).round() as u32)
    }
}

/// Кламп прямоугольника (x0,y0,x1,y1) в границы [0,0,max_w,max_h]
/// с минимальным размером 1×1.
fn clamp_rect(x0: f32, y0: f32, x1: f32, y1: f32, max_w: f32, max_h: f32) -> (f32, f32, f32, f32) {
    let (mut x0, mut x1) = (x0.clamp(0.0, max_w), x1.clamp(0.0, max_w));
    let (mut y0, mut y1) = (y0.clamp(0.0, max_h), y1.clamp(0.0, max_h));
    if x1 - x0 < 1.0 {
        x1 = (x0 + 1.0).min(max_w);
        x0 = x1 - 1.0;
    }
    if y1 - y0 < 1.0 {
        y1 = (y0 + 1.0).min(max_h);
        y0 = y1 - 1.0;
    }
    (x0, y0, x1, y1)
}

/// Наложение пропорции на прямоугольник при перетаскивании угловой ручки:
/// курсор (`cx`,`cy`) задаёт направление от якоря (`ax`,`ay`), сторона по
/// доминирующей оси ведёт, вторая восстанавливается по `ratio`, затем кламп
/// в границы изображения.
fn enforce_ratio(
    cx: f32,
    cy: f32,
    ax: f32,
    ay: f32,
    ratio: Option<f32>,
    max_w: f32,
    max_h: f32,
) -> (f32, f32, f32, f32) {
    let (x0, y0, x1, y1) = clamp_rect(ax.min(cx), ay.min(cy), ax.max(cx), ay.max(cy), max_w, max_h);
    let Some(ratio) = ratio else {
        return (x0, y0, x1, y1);
    };
    let sx = if cx >= ax { 1.0 } else { -1.0 };
    let sy = if cy >= ay { 1.0 } else { -1.0 };
    let avail_x = if sx > 0.0 { max_w - ax } else { ax };
    let avail_y = if sy > 0.0 { max_h - ay } else { ay };
    let dx = (cx - ax).abs().max(1.0);
    let dy = (cy - ay).abs().max(1.0);
    let (mut w, mut h) = if dx / dy > ratio {
        (dx, dx / ratio)
    } else {
        (dy * ratio, dy)
    };
    if w > avail_x.max(1.0) {
        w = avail_x.max(1.0);
        h = w / ratio;
    }
    if h > avail_y.max(1.0) {
        h = avail_y.max(1.0);
        w = h * ratio;
    }
    let (x1c, y1c) = (ax + w * sx, ay + h * sy);
    (ax.min(x1c), ay.min(y1c), ax.max(x1c), ay.max(y1c))
}

/// Приведение пути к расширению выбранного формата экспорта.
fn with_extension(path: std::path::PathBuf, ext: &str) -> std::path::PathBuf {
    let matches = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext));
    if matches {
        path
    } else {
        path.with_extension(ext)
    }
}

/// RGB (0..255) → HSL: h в градусах 0..360, s/l в процентах 0..100.
/// Классические формулы (для пипетки - формат «HSL(h°, s%, l%)»).
fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if (max - min).abs() < f32::EPSILON {
        return (0.0, 0.0, l * 100.0);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s * 100.0, l * 100.0)
}

/// Hex-цвет «#RRGGBB» / «RRGGBB» → (r, g, b) в 0..1. None - некорректный.
/// Разбор hex-цвета «#RRGGBB» (или «RRGGBB») → RGB 0..1. Используется и
/// панелью фона, и пипеткой (main.rs).
pub(crate) fn parse_hex_color(text: &str) -> Option<(f32, f32, f32)> {
    let hex = text.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some((
        ((v >> 16) & 0xFF) as f32 / 255.0,
        ((v >> 8) & 0xFF) as f32 / 255.0,
        (v & 0xFF) as f32 / 255.0,
    ))
}

/// Результат воркера: пиксельная операция (`make`) + метаданные исходника.
#[allow(clippy::too_many_arguments)]
fn make_decoded(
    make: impl FnOnce() -> anyhow::Result<(Pixels, u32, u32)>,
    path: String,
    hdr: bool,
    file_size: u64,
    format: String,
    bit_depth: u32,
    exif: Vec<(String, String)>,
    meta: crate::render::image_pass::ImageMeta,
) -> anyhow::Result<DecodedImage> {
    let (pixels, width, height) = make()?;
    Ok(DecodedImage {
        path,
        width,
        height,
        pixels: Arc::new(pixels),
        hdr,
        file_size,
        format,
        bit_depth,
        exif,
        meta,
        // Воркеры правок не пересчитывают миниатюру фона - она живёт
        // отдельно в ImagePass (bg_thumb) и переживает операции.
        bg_thumb: None,
        hist_thumb: None,
        decode_duration: None,
        bg_thumb_duration: None,
        ..DecodedImage::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_rect_fits() {
        // 16:9 в 1920×1080 → 1920×1080; 1:1 в 1920×1080 → 1080×1080.
        assert_eq!(ratio_rect(1920, 1080, 16.0 / 9.0), (1920, 1080));
        assert_eq!(ratio_rect(1920, 1080, 1.0), (1080, 1080));
        assert_eq!(ratio_rect(800, 600, 3.0 / 2.0), (800, 533));
    }

    #[test]
    fn clamp_rect_bounds_and_min_size() {
        // Рамка за границами клампится, минимальный размер 1×1.
        assert_eq!(
            clamp_rect(-10.0, -5.0, 3.0, 2.0, 100.0, 100.0),
            (0.0, 0.0, 3.0, 2.0)
        );
        let r = clamp_rect(50.0, 50.0, 50.0, 50.0, 100.0, 100.0);
        assert!((r.2 - r.0) >= 1.0 && (r.3 - r.1) >= 1.0);
        // Кламп у правого нижнего угла не выходит за границы.
        let r = clamp_rect(99.0, 99.0, 110.0, 110.0, 100.0, 100.0);
        assert!(r.2 <= 100.0 && r.3 <= 100.0 && r.0 >= 0.0 && r.1 >= 0.0);
    }

    #[test]
    fn enforce_ratio_free_mode_is_clamp() {
        let r = enforce_ratio(80.0, 40.0, 10.0, 10.0, None, 100.0, 100.0);
        assert_eq!(r, (10.0, 10.0, 80.0, 40.0));
    }

    #[test]
    fn enforce_ratio_square() {
        // Тянем BR-ручку: якорь TL (10,10), курсор (60,40) → доминирует
        // ширина → высота = 50 → (10,10,60,60).
        let r = enforce_ratio(60.0, 40.0, 10.0, 10.0, Some(1.0), 100.0, 100.0);
        assert_eq!(r, (10.0, 10.0, 60.0, 60.0));
    }

    #[test]
    fn enforce_ratio_clamps_to_bounds() {
        // Пропорция не выпускает рамку за границы изображения.
        let r = enforce_ratio(200.0, 200.0, 10.0, 10.0, Some(1.0), 100.0, 100.0);
        assert_eq!(r, (10.0, 10.0, 100.0, 100.0));
    }

    #[test]
    fn enforce_ratio_reverse_direction() {
        // Тянем TL-ручку влево-вверх: якорь BR (60,60), курсор (20,50) →
        // ширина 40 ведёт, высота 40 → (20,20,60,60).
        let r = enforce_ratio(20.0, 50.0, 60.0, 60.0, Some(1.0), 100.0, 100.0);
        assert_eq!(r, (20.0, 20.0, 60.0, 60.0));
    }

    #[test]
    fn rgb_to_hsl_primaries() {
        // Чистые цвета: hue 0/120/240, серый - s=0.
        assert_eq!(rgb_to_hsl(255, 0, 0).0.round(), 0.0);
        assert_eq!(rgb_to_hsl(0, 255, 0).0.round(), 120.0);
        assert_eq!(rgb_to_hsl(0, 0, 255).0.round(), 240.0);
        let (_, s, _) = rgb_to_hsl(128, 128, 128);
        assert_eq!(s, 0.0);
        // Чёрный/белый: l 0/100.
        assert_eq!(rgb_to_hsl(0, 0, 0).2, 0.0);
        assert_eq!(rgb_to_hsl(255, 255, 255).2, 100.0);
        // Красный/белый mix: hue в красном секторе.
        let (h, _, _) = rgb_to_hsl(255, 128, 128);
        assert!(h < 15.0 || h > 345.0, "hue красного оттенка: {h}");
    }

    #[test]
    fn eyedropper_card_bounds_and_strings() {
        // Проверка форматирования текста пипетки для белого и ярких цветов:
        let (r, g, b) = (255, 255, 255);
        let hex = format!("#{r:02X}{g:02X}{b:02X}");
        let rgb = format!("RGB({r}, {g}, {b})");
        let (h, s, l) = rgb_to_hsl(r, g, b);
        let hsl = format!("HSL({h:.0}°, {s:.0}%, {l:.0}%)");
        assert_eq!(hex, "#FFFFFF");
        assert_eq!(rgb, "RGB(255, 255, 255)");
        assert_eq!(hsl, "HSL(0°, 0%, 100%)");

        // Яркий красный (граница 359 градусов):
        let (r2, g2, b2) = (255, 0, 4);
        let (h2, s2, l2) = rgb_to_hsl(r2, g2, b2);
        let hsl2 = format!("HSL({h2:.0}°, {s2:.0}%, {l2:.0}%)");
        assert_eq!(hsl2, "HSL(359°, 100%, 50%)");

        // Геометрия привязки карточки (clamp) у правого и нижнего краёв окна:
        let win_w = 1280.0f32;
        let win_h = 720.0f32;
        let card_w = 245.0f32;
        let card_h = 78.0f32;

        let clamp_pos = |pos: f32, card_size: f32, win_size: f32| -> f32 {
            let max_bound = (win_size - card_size - 8.0).max(8.0);
            (pos + 18.0).clamp(8.0, max_bound)
        };

        // В центре окна:
        let cx = clamp_pos(500.0, card_w, win_w);
        let cy = clamp_pos(300.0, card_h, win_h);
        assert_eq!(cx, 518.0);
        assert_eq!(cy, 318.0);

        // У правого края (курсор 1275 px при окне 1280 px):
        let cx_edge = clamp_pos(1275.0, card_w, win_w);
        assert_eq!(cx_edge, win_w - card_w - 8.0);
        assert!(cx_edge + card_w <= win_w - 8.0);

        // У нижнего края (курсор 715 px при окне 720 px):
        let cy_edge = clamp_pos(715.0, card_h, win_h);
        assert_eq!(cy_edge, win_h - card_h - 8.0);
        assert!(cy_edge + card_h <= win_h - 8.0);

        // У левого верхнего края (курсор 0 px):
        let cx_zero = clamp_pos(0.0, card_w, win_w);
        let cy_zero = clamp_pos(0.0, card_h, win_h);
        assert_eq!(cx_zero, 18.0);
        assert_eq!(cy_zero, 18.0);
    }

    #[test]
    fn color_field_ranges_cover_all_params() {
        // Таблица диапазонов: нейтрали совпадают с ColorAdjustment::default,
        // позиция слайдера нейтрали симметрична.
        for field in 0..12 {
            let (lo, hi, def) = ImageEditor::color_range(field);
            assert!(lo < hi, "поле {field}: диапазон вырожден");
            let c = ColorAdjustment::default();
            assert!(
                (ImageEditor::color_get(c, field) - def).abs() < 1e-6,
                "поле {field}"
            );
        }
        // Поворот: −45..45, нейтраль 0.
        assert_eq!(ImageEditor::color_range(12), (-45.0, 45.0, 0.0));
    }

    #[test]
    fn with_extension_appends_and_keeps() {
        use std::path::PathBuf;
        assert_eq!(
            with_extension(PathBuf::from("/tmp/photo"), "png"),
            PathBuf::from("/tmp/photo.png")
        );
        assert_eq!(
            with_extension(PathBuf::from("/tmp/photo.jpg"), "png"),
            PathBuf::from("/tmp/photo.png")
        );
        assert_eq!(
            with_extension(PathBuf::from("/tmp/photo.PNG"), "png"),
            PathBuf::from("/tmp/photo.PNG")
        );
    }
}
