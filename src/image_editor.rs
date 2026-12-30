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

use std::cell::{Cell, Ref, RefCell, RefMut};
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
    fs_busy: Rc<Cell<bool>>,
    weak_self: Weak<RefCell<ImageEditor>>,
    /// Состояния ПЕРЕД каждой операцией в пределах бюджета памяти.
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
    /// Only successful in-place publication moves this checkpoint.
    saved: Option<EditSnapshot>,
    saving: Option<EditSnapshot>,
}

impl ImageEditor {
    pub fn new(
        renderer: Rc<RefCell<Renderer>>,
        ui: slint::Weak<crate::MainWindow>,
        fs_busy: Rc<Cell<bool>>,
    ) -> Rc<RefCell<Self>> {
        let (tx, rx) = crossbeam_channel::bounded::<EditResult>(8);
        let editor = Rc::new(RefCell::new(Self {
            renderer,
            ui,
            fs_busy,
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
            saved: None,
            saving: None,
        }));
        // Poll-таймер запускается в spawn_task() и останавливается в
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
        self.saved = None;
        self.saving = None;
        // A late worker from the old document cannot mutate the next one.
        self.poll_timer.stop();
        (self.result_tx, self.result_rx) = crossbeam_channel::bounded(8);
        self.tasks = 0;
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
        snap.buffer_orient = self.buffer_orient;
        if self.original.is_none() {
            self.original = Some(snap.clone());
        }
        self.undo.push(snap);
        // Новая операция обрывает redo-ветку (стандартное поведение).
        self.redo.clear();
        trim_history(&mut self.undo, HISTORY_BYTES);
        if let Some(ui) = self.ui() {
            ui.set_can_undo(true);
            ui.set_can_redo(false);
            ui.set_edited(true);
        }
    }

    // Rotation and color may coalesce during a bake. Never accept them while
    // showing the original or waiting for the file to move or disappear.
    pub(crate) fn is_readonly_document(&self) -> bool {
        self.pass_ref().is_some_and(|pass| {
            pass.active_image()
                .is_some_and(|img| img.is_readonly_document())
        })
    }

    fn edits_frozen(&self) -> bool {
        self.fs_busy.get() || self.compare_saved.is_some() || self.is_readonly_document()
    }

    fn push_undo(&mut self) {
        if self.edits_frozen() {
            return;
        }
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
        if self.is_readonly_document() {
            return;
        }
        if self.is_busy() || self.compare_saved.is_some() {
            return;
        }
        let Some(snap) = self.undo.pop() else { return };
        // Снапшот в отдельную переменную: временный заём пасса не должен
        // жить до мутации self.redo (pass() занимает self на время RefMut).
        let cur = self.pass().edit_snapshot();
        if let Some(mut cur) = cur {
            cur.buffer_orient = self.buffer_orient;
            self.redo.push(cur);
            trim_history(&mut self.redo, HISTORY_BYTES);
        }
        self.crop_cancel();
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
        if self.is_readonly_document() {
            return;
        }
        if self.is_busy() || self.compare_saved.is_some() {
            return;
        }
        let Some(snap) = self.redo.pop() else { return };
        // Снапшот отдельно (см. undo): RefMut пасса не пересекается с мутацией.
        let cur = self.pass().edit_snapshot();
        if let Some(mut cur) = cur {
            cur.buffer_orient = self.buffer_orient;
            self.undo.push(cur);
            trim_history(&mut self.undo, HISTORY_BYTES);
        }
        self.crop_cancel();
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
        if on && self.is_busy() {
            return false;
        }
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
            let mut cur = cur;
            cur.buffer_orient = self.buffer_orient;
            self.compare_saved = Some(cur);
            self.crop_cancel();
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
        if self.is_readonly_document() {
            return;
        }
        if self.is_busy() || self.compare_saved.is_some() {
            return;
        }
        let Some(first) = self.original.clone() else {
            return;
        };
        // Снапшот отдельно (см. undo): RefMut пасса не пересекается с мутацией.
        let cur = self.pass().edit_snapshot();
        if let Some(mut cur) = cur {
            cur.buffer_orient = self.buffer_orient;
            self.redo.push(cur);
            trim_history(&mut self.redo, HISTORY_BYTES);
        }
        self.undo.clear();
        self.crop_cancel();
        self.buffer_orient = first.buffer_orient;
        self.pass().restore_edit(first);
        self.after_state_change();
        if let Some(ui) = self.ui() {
            ui.set_can_undo(false);
            ui.set_can_redo(!self.redo.is_empty());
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
        if self.edits_frozen() {
            return;
        }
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
        self.crop_cancel();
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
        if self.pass().edit_snapshot().is_none() {
            return;
        }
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

    pub(crate) fn accepts_color(c: ColorAdjustment) -> bool {
        (0..12).all(|field| {
            let (lo, hi, _) = Self::color_range(field);
            (lo..=hi).contains(&Self::color_get(c, field))
        })
    }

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
        if self.is_readonly_document() {
            return;
        }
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
        if self.edits_frozen() {
            return;
        }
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
        if self.edits_frozen() {
            return;
        }
        self.push_undo();
        let deg = self.pass().straighten();
        self.pass().set_straighten(deg, on);
        self.sync_color_sliders();
        self.request_redraw();
    }

    /// Кнопка «Сбросить цвет» (только цветокоррекция целиком).
    pub fn reset_color(&mut self) {
        if self.edits_frozen() {
            return;
        }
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

    pub(crate) fn apply_named_color(&mut self, color: ColorAdjustment) -> bool {
        if self.edits_frozen() || self.is_busy() || !self.pass().has_image() {
            return false;
        }
        if self.pass().color() != color {
            self.push_undo();
            self.pass().set_color(color);
            self.preset_index = self.detect_preset();
            self.sync_color_sliders();
            self.request_redraw();
        }
        true
    }

    /// Пресет цветокоррекции: 0 Оригинал, 1 Ч/Б, 2 Сепия, 3 Контраст,
    /// 4 Тёплая плёнка, 5 Холодный тон, 6 Мягкий (Matte). Один пресет -
    /// один шаг в undo-стеке.
    pub fn apply_preset(&mut self, index: i32) {
        if self.edits_frozen() {
            return;
        }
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
        if self.is_readonly_document() {
            return;
        }
        if self.edits_frozen() {
            return;
        }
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
        if self.is_readonly_document() {
            return;
        }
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
        let mut px = if color.sharpen > 0.0 {
            let Pixels::U8(sharp) = crate::render::image_edit::sharpen_pixels(
                thumb.pixels.as_ref(),
                thumb.width,
                thumb.height,
                color.sharpen,
            ) else {
                return;
            };
            sharp
        } else {
            rgba.clone()
        };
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
        ui.set_edited(self.is_dirty());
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
        if self.is_readonly_document() {
            return;
        }
        let Some(ui) = self.ui() else { return };
        if ui.get_crop_open() || self.is_busy() || self.compare_saved.is_some() {
            return;
        }
        let Some(snap) = self.pass().edit_snapshot() else {
            return;
        };
        if snap.img.is_proxy && snap.img.file_version.is_none() {
            return;
        }
        ui.set_color_open(false);
        ui.set_resize_open(false);
        ui.set_save_open(false);
        ui.set_bg_open(false);
        ui.set_crop_open(true);
        ui.set_crop_ratio_index(0);
        self.crop_ratio = None;
        self.crop_undo = Some(snap);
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
        // The overlay never changes the applied crop. Restoring an old
        // snapshot here could overwrite a later rotation, resize or undo.
        self.crop_undo = None;
        self.drag = CropDrag::None;
        self.drag_rect = None;
        self.crop_ratio = None;
        if let Some(ui) = self.ui()
            && ui.get_crop_open()
        {
            self.sync_timer.stop();
            ui.set_crop_open(false);
            self.request_redraw();
        }
    }

    pub fn crop_apply(&mut self) {
        if self.is_readonly_document() {
            return;
        }
        if self.is_busy() {
            return;
        }
        let Some(before) = self.crop_undo.take() else {
            return;
        };
        let frame = self.current_drag_rect(before.img.width, before.img.height);
        self.crop_cancel();
        let Some(current) = self.pass().edit_snapshot() else {
            return;
        };
        let (w, h) = (current.img.width, current.img.height);
        if !current.img.same_pixels(&before.img)
            || (w, h) != (before.img.width, before.img.height)
            || current.crop != before.crop
        {
            return;
        }
        let rect = Rect::new(
            frame.0.round() as u32,
            frame.1.round() as u32,
            (frame.2 - frame.0).round().max(1.0) as u32,
            (frame.3 - frame.1).round().max(1.0) as u32,
        );
        if let Err(err) = validate_crop(rect, w, h) {
            self.report_error("Обрезка", err);
            return;
        }
        let effective = (rect != Rect::new(0, 0, w, h)).then_some(rect);
        if current.crop != effective {
            self.push_snapshot(current);
            self.pass().set_crop(effective);
            if let Some(ui) = self.ui() {
                ui.set_edited(self.is_dirty());
            }
            self.request_redraw();
        }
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
            let (ox, oy) = self.pass().crop_origin();
            let (w, h) = ratio_rect(dw, dh, ratio);
            let cur = self.current_drag_rect(dw, dh);
            let x = ((cur.0 + cur.2 - w as f32) / 2.0).clamp(ox, ox + (dw - w) as f32);
            let y = ((cur.1 + cur.3 - h as f32) / 2.0).clamp(oy, oy + (dh - h) as f32);
            self.drag_rect = Some((x, y, x + w as f32, y + h as f32));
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
        self.drag_crop_to(ix, iy);
        self.sync_crop_ui();
    }

    fn drag_crop_to(&mut self, ix: f32, iy: f32) {
        let pass = self.pass();
        let (dw, dh) = pass.display_dims();
        let (ox, oy) = pass.crop_origin();
        drop(pass);
        // The pointer and overlay use source pixels. Constrain the drag
        // locally to the visible area when cropping an already cropped image.
        let (ix, iy) = (ix - ox, iy - oy);
        let (max_w, max_h) = (dw as f32, dh as f32);
        const MIN_SIZE: f32 = 16.0;
        let (x0, y0, x1, y1) = match self.drag {
            CropDrag::Move {
                start_rect,
                start_pt,
            } => {
                let (w, h) = (start_rect.2 - start_rect.0, start_rect.3 - start_rect.1);
                let x0 = (start_rect.0 + ix - start_pt.0).clamp(0.0, (max_w - w).max(0.0));
                let y0 = (start_rect.1 + iy - start_pt.1).clamp(0.0, (max_h - h).max(0.0));
                (x0, y0, x0 + w, y0 + h)
            }
            CropDrag::Resize {
                start_rect, handle, ..
            } => {
                let (mut x0, mut y0, mut x1, mut y1) = (
                    start_rect.0 - ox,
                    start_rect.1 - oy,
                    start_rect.2 - ox,
                    start_rect.3 - oy,
                );
                match handle {
                    CropHandle::TL | CropHandle::TR | CropHandle::BL | CropHandle::BR => {
                        let left = matches!(handle, CropHandle::TL | CropHandle::BL);
                        let top = matches!(handle, CropHandle::TL | CropHandle::TR);
                        let (ax, cx) = if left {
                            (x1, ix.min(x1 - MIN_SIZE))
                        } else {
                            (x0, ix.max(x0 + MIN_SIZE))
                        };
                        let (ay, cy) = if top {
                            (y1, iy.min(y1 - MIN_SIZE))
                        } else {
                            (y0, iy.max(y0 + MIN_SIZE))
                        };
                        enforce_ratio(cx, cy, ax, ay, self.crop_ratio, max_w, max_h)
                    }
                    CropHandle::Top | CropHandle::Bottom => {
                        let top = handle == CropHandle::Top;
                        let mut h = if top {
                            (y1 - iy).max(MIN_SIZE).min(y1)
                        } else {
                            (iy - y0).max(MIN_SIZE).min(max_h - y0)
                        };
                        if let Some(r) = self.crop_ratio {
                            h = h.min(max_w / r);
                            let w = (h * r).min(max_w);
                            x0 = ((x0 + x1 - w) / 2.0).clamp(0.0, max_w - w);
                            x1 = x0 + w;
                        }
                        if top {
                            y0 = y1 - h;
                        } else {
                            y1 = y0 + h;
                        }
                        (x0, y0, x1, y1)
                    }
                    CropHandle::Left | CropHandle::Right => {
                        let left = handle == CropHandle::Left;
                        let mut w = if left {
                            (x1 - ix).max(MIN_SIZE).min(x1)
                        } else {
                            (ix - x0).max(MIN_SIZE).min(max_w - x0)
                        };
                        if let Some(r) = self.crop_ratio {
                            w = w.min(max_h * r);
                            let h = (w / r).min(max_h);
                            y0 = ((y0 + y1 - h) / 2.0).clamp(0.0, max_h - h);
                            y1 = y0 + h;
                        }
                        if left {
                            x0 = x1 - w;
                        } else {
                            x1 = x0 + w;
                        }
                        (x0, y0, x1, y1)
                    }
                }
            }
            CropDrag::None => return,
        };
        self.drag_rect = Some((x0 + ox, y0 + oy, x1 + ox, y1 + oy));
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
        if self.is_readonly_document() {
            return;
        }
        let Some(ui) = self.ui() else { return };
        if ui.get_resize_open() {
            return;
        }
        self.crop_cancel();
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
        if self.is_readonly_document() {
            return;
        }
        if self.is_busy() || self.compare_saved.is_some() {
            return;
        }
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
        self.crop_cancel();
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
        self.crop_cancel();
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
        self.pass_ref()
            .and_then(|pass| pass.active_image().map(|img| raster_save_name(img, format)))
            .unwrap_or_else(|| format!("image_edited.{}", format.extension()))
    }

    /// «Сохранить» (Ctrl+S): записать правки в ТЕКУЩИЙ файл в его исходном
    /// формате (подтверждение перезаписи - со стороны UI/main.rs).
    /// После успешной записи признак несохранённых изменений сбрасывается.
    pub fn save_direct(&mut self) {
        let Some(snap) = self.pass().edit_snapshot() else {
            return;
        };
        if snap.img.is_readonly_document() {
            return;
        }
        let path = std::path::PathBuf::from(&snap.img.path);
        let Some(format) = direct_format(&path, &snap.img.meta.signature) else {
            self.report_error(
                "Сохранение",
                anyhow::anyhow!("Для этого формата используйте «Сохранить как…»"),
            );
            return;
        };
        if snap.img.file_version.is_none() {
            self.report_error(
                "Сохранение",
                anyhow::anyhow!("Невозможно проверить исходный файл"),
            );
            return;
        }
        self.export_to(path, format, 92, true);
    }

    /// Копировать текущее изображение (с применёнными правками) в буфер
    /// обмена как PNG (Ctrl+C). Экспорт - в рабочем потоке; результат -
    /// через poll_results (тост «Изображение скопировано»).
    pub fn copy_image_to_clipboard(&mut self) {
        if self.is_busy() {
            return;
        }
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        self.spawn_task(EditTask::CopyImage, move || {
            let pixels = checked_pixels(&mut snap)?;
            let png = export_pixels(
                &pixels,
                snap.img.width,
                snap.img.height,
                Orientation::default(),
                snap.crop,
                snap.color,
                ExportFormat::Png,
                90,
                snap.straighten,
                snap.straighten_auto,
            )?;
            anyhow::ensure!(
                crate::clipboard::copy_image_png(&png),
                "не удалось записать изображение в буфер обмена"
            );
            Ok((DecodedImage::default(), None))
        });
    }

    pub fn is_dirty(&self) -> bool {
        let Some(base) = self.saved.as_ref().or(self.original.as_ref()) else {
            return false;
        };
        let current = self
            .compare_saved
            .clone()
            .or_else(|| self.pass_ref()?.edit_snapshot());
        current.as_ref().is_none_or(|snap| !same_edit(base, snap))
    }

    pub fn is_busy(&self) -> bool {
        self.fs_busy.get()
            || self.tasks > 0
            || self.pending_orient.is_some()
            || self.in_flight_target.is_some()
    }

    pub fn file_version(&self) -> Option<crate::files::FileVersion> {
        self.pass_ref()?.edit_snapshot()?.img.file_version
    }

    fn record_saved(&mut self, output: &DecodedImage) {
        let (Some(saved), Some(version)) = (self.saving.take(), output.file_version) else {
            return; // Save As is a copy. The source remains unchanged.
        };
        self.saved = Some(saved);
        self.pass().update_file_version(version);
        if output.has_cpu_pixels() && self.pass().edit_snapshot().is_some_and(|s| s.img.is_proxy) {
            self.pass().upgrade_to_full(output.clone());
            self.request_redraw();
        }
        for snap in self.history_mut() {
            if snap.img.is_proxy && output.has_cpu_pixels() {
                snap.img = output.clone();
            }
            snap.img.file_version = Some(version);
        }
        // Pinning the original can replace a small proxy with a large buffer.
        trim_history(&mut self.undo, HISTORY_BYTES);
        trim_history(&mut self.redo, HISTORY_BYTES);
    }

    fn history_mut(&mut self) -> impl Iterator<Item = &mut EditSnapshot> {
        self.undo
            .iter_mut()
            .chain(&mut self.redo)
            .chain(&mut self.original)
            .chain(&mut self.saved)
            .chain(&mut self.crop_undo)
            .chain(&mut self.compare_saved)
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
        for snap in self.history_mut() {
            snap.img.path = s.clone();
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
        let suggested = ui.get_save_file_name();
        let default_name = if crate::files::valid_file_name(&suggested)
            && image_format(std::path::Path::new(suggested.as_str())) == Some(format)
        {
            suggested.to_string()
        } else {
            self.default_save_name(format)
        };
        let Some(path) = crate::dialog::save_file(
            "Сохранить изображение как…",
            match format {
                ExportFormat::Png => &[("PNG", &["png"])],
                ExportFormat::Jpeg => &[("JPEG", &["jpg", "jpeg"])],
                ExportFormat::Webp => &[("WebP", &["webp"])],
                ExportFormat::Bmp => &[("BMP", &["bmp"])],
            },
            &default_name,
        ) else {
            tracing::info!(target: "app", "диалог сохранения отменён");
            return;
        };
        self.export_to(path, format, quality, false);
    }

    fn export_to(
        &mut self,
        path: std::path::PathBuf,
        format: ExportFormat,
        quality: u8,
        replace: bool,
    ) {
        if self.is_busy() || self.compare_saved.is_some() {
            self.report_error(
                "Сохранение",
                anyhow::anyhow!("Дождитесь окончания операции и закройте сравнение"),
            );
            return;
        }
        if image_format(&path) != Some(format) {
            self.report_error(
                "Сохранение",
                anyhow::anyhow!("Укажите расширение .{}", format.extension()),
            );
            return;
        }
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        snap.buffer_orient = self.buffer_orient;
        if replace && snap.img.is_readonly_document() {
            return;
        }
        self.saving = replace.then(|| snap.clone());
        // Before replacing a source that backs proxy history, pin its real
        // samples. Later undo must never decode the edited file as the original.
        let original = self
            .original
            .as_ref()
            .filter(|s| replace && s.img.is_proxy)
            .map(|s| s.img.clone());
        self.spawn_task(EditTask::Export, move || {
            let pixels = checked_pixels(&mut snap)?;
            let data = export_pixels(
                &pixels,
                snap.img.width,
                snap.img.height,
                Orientation::default(),
                snap.crop,
                snap.color,
                format,
                quality,
                snap.straighten,
                snap.straighten_auto,
            )?;
            let mut stage = crate::files::StagedFile::bytes(&path, &data)?;
            let mut output = DecodedImage {
                path: path.display().to_string(),
                ..Default::default()
            };
            if replace {
                let expected = snap
                    .img
                    .file_version
                    .ok_or_else(|| anyhow::anyhow!("неизвестная версия файла"))?;
                if !snap.img.baked {
                    output = snap.img;
                } else if let Some(mut source) = original {
                    source.ensure_cpu_pixels()?;
                    output = source;
                }
                output.file_version = Some(stage.replace(&path, expected)?);
            } else {
                stage.publish_new(&path).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        anyhow::anyhow!("Файл уже существует. Выберите новое имя")
                    } else {
                        e.into()
                    }
                })?;
            }
            tracing::info!(target: "app", path = %path.display(), bytes = data.len(), "изображение сохранено");
            Ok((output, None))
        });
    }

    /// Применить цепочку правок по спецификации KOMA_EDIT:
    /// `rot90|rot180|rot270|fliph|flipv|crop=x,y,w,h|color=b,c,s,g`,
    /// разделитель `;`. Для автоматической проверки трансформаций.
    /// Кроп/цвет применяются ДО поворотов: результат bake несёт кроп из
    /// снапшота на момент запуска воркера - иначе он перезапишет поздний кроп.
    pub fn apply_diag_edits(&mut self, spec: &str) {
        if self.edits_frozen() {
            return;
        }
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
                    if let [x, y, w, h] = nums[..] {
                        let rect = Rect::new(x, y, w, h);
                        let Some(snap) = self.pass().edit_snapshot() else {
                            return;
                        };
                        if let Err(err) = validate_crop(rect, snap.img.width, snap.img.height) {
                            self.report_error("Обрезка", err);
                            return;
                        }
                        self.crop_cancel();
                        self.pass().set_crop(Some(rect));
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
        self.export_to(path, format, quality, false);
    }

    // ------------------------------------------------------------------
    // Воркеры и результаты
    // ------------------------------------------------------------------

    fn spawn_task(
        &mut self,
        task: EditTask,
        work: impl FnOnce() -> anyhow::Result<(DecodedImage, Option<Rect>)> + Send + 'static,
    ) {
        let tx = self.result_tx.clone();
        if let Err(err) = std::thread::Builder::new().spawn(move || {
            let _ = tx.send(run_edit(task, work));
        }) {
            match task {
                EditTask::BakeOrientation(_) => self.in_flight_target = None,
                EditTask::Export => self.saving = None,
                _ => {}
            }
            self.report_error("Редактор", err.into());
            return;
        }
        self.tasks += 1;
        let Some(ui) = self.ui() else { return };
        ui.set_edit_busy(true);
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
        self.spawn_task(EditTask::Resize, move || {
            let pixels = checked_pixels(&mut snap)?;
            let (w, h) = (snap.img.width, snap.img.height);
            let resized = match snap.crop {
                Some(rect) => {
                    let cropped = crop_pixels(&pixels, w, rect);
                    resize_pixels(&cropped, rect.w, rect.h, dst_w, dst_h, method)?
                }
                None => resize_pixels(&pixels, w, h, dst_w, dst_h, method)?,
            };
            Ok((baked_image(snap.img, resized, dst_w, dst_h), None))
        });
    }

    /// Выпекание ориентации в буфер в рабочем потоке (точная перестановка).
    /// Кроп преобразуется вместе с буфером - видимая область не меняется.
    fn spawn_bake(&mut self, target: Orientation) {
        let Some(mut snap) = self.pass().edit_snapshot() else {
            return;
        };
        self.spawn_task(EditTask::BakeOrientation(target), move || {
            let pixels = checked_pixels(&mut snap)?;
            let (w, h) = (snap.img.width, snap.img.height);
            let crop_new = snap.crop.map(|r| target.map_rect(r, w, h));
            let (bw, bh) = target.dims(w, h);
            if let Some(rect) = crop_new {
                validate_crop(rect, bw, bh)?;
            }
            let baked = target.bake_pixels(&pixels, w, h);
            Ok((baked_image(snap.img, baked, bw, bh), crop_new))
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
                        // Snapshot at commit so failures preserve redo and a
                        // concurrent color edit remains a separate undo step.
                        self.push_undo();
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
                        self.push_undo();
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
                        self.in_flight_target = None;
                        self.report_error("Поворот", err);
                        false
                    }
                },
                EditTask::Export => match res.img {
                    Ok(img) => {
                        self.record_saved(&img);
                        if let Some(ui) = self.ui() {
                            ui.set_status_text(format!("Сохранено: {}", img.path).into());
                        }
                        false
                    }
                    Err(err) => {
                        self.saving = None;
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
            ui.set_edited(self.is_dirty());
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

fn validate_crop(rect: Rect, w: u32, h: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        !rect.is_empty()
            && rect.x.checked_add(rect.w).is_some_and(|x| x <= w)
            && rect.y.checked_add(rect.h).is_some_and(|y| y <= h),
        "рамка выходит за границы изображения"
    );
    Ok(())
}

// A document member name is display-only, never a proposed filesystem path.
fn raster_save_name(img: &DecodedImage, format: ExportFormat) -> String {
    let base = std::path::Path::new(&img.path)
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("image");
    if let Some(page) = img.document_page().filter(|_| img.is_readonly_document()) {
        return format!("{base}_page-{}.{}", page.index + 1, format.extension());
    }
    format!("{base}_edited.{}", format.extension())
}

fn checked_pixels(snap: &mut EditSnapshot) -> anyhow::Result<Arc<Pixels>> {
    let (w, h) = (snap.img.width, snap.img.height);
    if let Some(rect) = snap.crop {
        validate_crop(rect, w, h)?;
    }
    let pixels = snap.img.ensure_cpu_pixels()?;
    anyhow::ensure!(
        w > 0 && h > 0 && (w as usize).checked_mul(h as usize) == Some(pixels.pixel_count()),
        "размер буфера не соответствует изображению"
    );
    Ok(pixels)
}

// Every accepted task must deliver one terminal result, even if an image
// library unwinds. Otherwise the navigation guard remains busy indefinitely.
fn run_edit(
    task: EditTask,
    work: impl FnOnce() -> anyhow::Result<(DecodedImage, Option<Rect>)>,
) -> EditResult {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("сбой обработки изображения")));
    let (img, crop) = match result {
        Ok((img, crop)) => (Ok(img), crop),
        Err(err) => (Err(err), None),
    };
    EditResult { task, img, crop }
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

fn image_format(path: &std::path::Path) -> Option<ExportFormat> {
    ExportFormat::from_extension(path.extension()?.to_str()?)
}

fn direct_format(path: &std::path::Path, signature: &str) -> Option<ExportFormat> {
    let format = image_format(path)?;
    (ExportFormat::from_extension(signature) == Some(format)).then_some(format)
}

fn same_edit(a: &EditSnapshot, b: &EditSnapshot) -> bool {
    a.img.same_pixels(&b.img)
        && a.crop == b.crop
        && a.color == b.color
        && a.straighten == b.straighten
        && a.straighten_auto == b.straighten_auto
}

const HISTORY_BYTES: usize = 256 * 1024 * 1024;

fn trim_history(history: &mut Vec<EditSnapshot>, budget: usize) {
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0usize;
    let mut keep = 0;
    for snap in history.iter().rev().take(MAX_UNDO) {
        let pixels = &snap.img.pixels;
        if seen.insert(Arc::as_ptr(pixels)) {
            bytes = bytes.saturating_add(pixels.pixel_count() * pixels.bytes_per_pixel());
        }
        if keep > 0 && bytes > budget {
            break;
        }
        keep += 1;
    }
    history.drain(..history.len() - keep);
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

/// Keep the source identity across pixel edits. Only the worker's new
/// buffer represents this revision, even if its dimensions did not change.
fn baked_image(source: DecodedImage, pixels: Pixels, width: u32, height: u32) -> DecodedImage {
    DecodedImage {
        baked: true,
        width,
        height,
        pixels: Arc::new(pixels),
        bg_thumb: None,
        hist_thumb: None,
        decode_duration: None,
        bg_thumb_duration: None,
        ..source
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_export_name_uses_container_stem_not_member_name() {
        let mut img = DecodedImage {
            path: "album.cbz".into(),
            ..Default::default()
        };
        img.meta.archive_page = Some(crate::archive::ArchivePage {
            index: 0,
            count: 1,
            ordinal: 7,
            name: "chapter/secret.png".into(),
            crc32: 0,
            compressed_size: 1,
            uncompressed_size: 1,
        });
        assert_eq!(
            raster_save_name(&img, ExportFormat::Png),
            "album_page-1.png"
        );
    }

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

    fn test_edit() -> EditSnapshot {
        EditSnapshot {
            img: DecodedImage {
                width: 3,
                height: 2,
                pixels: Arc::new(Pixels::U8((0..24).collect())),
                ..Default::default()
            },
            crop: None,
            color: ColorAdjustment::default(),
            straighten: 0.0,
            straighten_auto: true,
            fit_mode: FitMode::Fit,
            buffer_orient: Orientation::default(),
        }
    }

    #[test]
    fn dirty_checkpoint_tracks_baked_pixels_and_live_edits() {
        let saved = test_edit();
        let mut current = saved.clone();
        assert!(same_edit(&saved, &current));
        current.color.brightness = 0.2;
        assert!(!same_edit(&saved, &current));
        current.color = saved.color;
        assert!(same_edit(&saved, &current));
        current.img.pixels = Arc::new(Orientation::default().rotated_180().bake_pixels(
            &saved.img.pixels,
            3,
            2,
        ));
        current.img.baked = true;
        assert!(!same_edit(&saved, &current));
        let redo = current.clone();
        assert!(same_edit(&current, &redo));
        assert!(!same_edit(&saved, &redo));
    }

    fn finish_worker(ed: &mut ImageEditor, success: bool) {
        let result = ed
            .result_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert_eq!(result.img.is_ok(), success);
        ed.result_tx.send(result).unwrap();
        let timer = Rc::clone(&ed.poll_timer);
        ed.poll_results(&timer);
        assert!(!ed.is_busy());
    }

    #[test]
    fn constrained_edges_keep_ratio_and_anchor_inside_previous_crop() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(DecodedImage {
            width: 200,
            height: 200,
            ..test_edit().img
        });
        ed.pass().set_crop(Some(Rect::new(40, 30, 100, 100)));
        ed.crop_preset(2);
        assert_eq!(ed.drag_rect, Some((40.0, 52.0, 140.0, 108.0)));
        for (handle, x, y, expected) in [
            (CropHandle::Bottom, 90., 130., (40., 40., 140., 96.25)),
            (CropHandle::Top, 90., 30., (40., 63.75, 140., 120.)),
            (CropHandle::Left, 40., 80., (73.75, 30., 130., 130.)),
            (CropHandle::Right, 140., 80., (50., 30., 106.25, 130.)),
        ] {
            ed.crop_ratio = Some(if matches!(handle, CropHandle::Left | CropHandle::Right) {
                9. / 16.
            } else {
                16. / 9.
            });
            ed.drag = CropDrag::Resize {
                start_rect: (50., 40., 130., 120.),
                handle,
                start_pt: (90., 80.),
            };
            ed.drag_crop_to(x, y);
            assert_eq!(ed.drag_rect, Some(expected));
        }
    }

    #[test]
    fn failed_proxy_bake_preserves_redo_and_clean_checkpoint() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(DecodedImage {
            is_proxy: true,
            ..test_edit().img
        });
        ed.apply_preset(1);
        ed.undo();
        ed.transform(Orientation::rotated_cw);
        finish_worker(&mut ed, false);
        assert!(ed.undo.is_empty() && !ed.is_dirty());
        ed.redo();
        assert!(ed.is_dirty());
    }

    #[test]
    fn undo_bake_preserves_color_changed_during_worker() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(test_edit().img);
        ed.transform(Orientation::rotated_cw);
        ed.apply_preset(1);
        finish_worker(&mut ed, true);
        ed.undo();
        assert_eq!(ed.pass().display_dims(), (3, 2));
        assert!(ed.set_compare(true));
        assert!(ed.is_dirty());
        assert!(!ed.set_compare(false));
        assert_eq!(ed.pass().color().saturation, 0.0);
        ed.undo();
        assert!(!ed.is_dirty());
    }

    #[test]
    fn pending_file_move_freezes_edits_until_worker_returns() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let busy = Rc::new(Cell::new(false));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::clone(&busy));
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(test_edit().img);
        ed.apply_preset(1);
        let before = ed.pass().edit_snapshot().unwrap();
        ed.crop_undo = Some(before.clone());
        ed.drag_rect = Some((0.0, 0.0, 2.0, 2.0));

        busy.set(true);
        ed.transform(Orientation::rotated_cw);
        ed.begin_color_edit();
        ed.apply_color_value(0, 0.2);
        ed.reset_color();
        ed.apply_preset(2);
        ed.crop_apply();
        ed.undo();

        busy.set(false);
        assert!(!ed.is_busy());
        assert_eq!(ed.undo.len(), 1);
        assert!(same_edit(&before, &ed.pass().edit_snapshot().unwrap()));
        assert!(ed.is_dirty());
        // A failed move keeps the in-progress crop usable.
        ed.crop_apply();
        assert_eq!(ed.pass().crop(), Some(Rect::new(0, 0, 2, 2)));
        assert_eq!(ed.undo.len(), 2);
    }

    #[test]
    fn comparison_cannot_publish_a_bake_over_restored_edits() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(test_edit().img);
        ed.push_undo();
        let crop = Rect::new(0, 0, 2, 2);
        ed.pass().set_crop(Some(crop));
        assert!(ed.set_compare(true));
        ed.transform(Orientation::rotated_cw);
        ed.begin_color_edit();
        ed.apply_color_value(0, 0.2);
        assert!(!ed.set_compare(false));
        assert!(!ed.is_busy());
        assert_eq!(ed.undo.len(), 1);
        assert_eq!(ed.pass().crop(), Some(crop));
        assert!(ed.is_dirty());
    }

    #[test]
    fn rotation_invalidates_portrait_crop_before_resize() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(DecodedImage {
            width: 600,
            height: 1200,
            pixels: Arc::new(Pixels::U8(vec![0; 600 * 1200 * 4])),
            ..Default::default()
        });
        let initial = ed.pass().edit_snapshot();
        ed.crop_undo = initial;
        ed.crop_preset(1);
        assert_eq!(ed.drag_rect, Some((0.0, 300.0, 600.0, 900.0)));
        ed.transform(Orientation::rotated_cw);
        finish_worker(&mut ed, true);
        assert!(ed.drag_rect.is_none() && ed.crop_undo.is_none());
        ed.crop_apply();
        assert_eq!(ed.pass().display_dims(), (1200, 600));
        assert!(ed.pass().crop().is_none());

        // Simulate stale state reaching the worker independently of the overlay.
        ed.pass().set_crop(Some(Rect::new(0, 300, 600, 600)));
        ed.spawn_resize(120, 60, ResizeMethod::Bilinear);
        finish_worker(&mut ed, false);
        ed.pass().set_crop(None);
        ed.spawn_resize(120, 60, ResizeMethod::Bilinear);
        finish_worker(&mut ed, true);
        assert_eq!(ed.pass().display_dims(), (120, 60));
        assert!(validate_crop(Rect::new(u32::MAX, 0, 2, 1), 120, 60).is_err());
    }

    #[test]
    fn missing_proxy_source_releases_copy_guard() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        let dir = crate::files::test_dir();
        ed.pass().set_decoded(DecodedImage {
            path: dir.join("missing.png").display().to_string(),
            width: 600,
            height: 1200,
            is_proxy: true,
            ..Default::default()
        });
        ed.copy_image_to_clipboard();
        ed.copy_image_to_clipboard();
        assert_eq!(ed.tasks, 1);
        finish_worker(&mut ed, false);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn undo_redo_restore_same_size_bakes_and_saved_revision() {
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        let original = test_edit().img;
        ed.pass().set_decoded(original.clone());
        ed.push_undo();
        let pixels = Orientation::default()
            .rotated_180()
            .bake_pixels(&original.pixels, 3, 2);
        let baked = baked_image(original.clone(), pixels, 3, 2);
        ed.pass().set_edited(baked.clone());
        assert!(ed.is_dirty());
        let saved = ed.pass().edit_snapshot();
        ed.saved = saved;
        ed.undo();
        assert!(ed.is_dirty());
        assert!(
            ed.pass()
                .edit_snapshot()
                .unwrap()
                .img
                .same_pixels(&original)
        );
        ed.redo();
        assert!(!ed.is_dirty());
        assert!(ed.pass().edit_snapshot().unwrap().img.same_pixels(&baked));
    }

    #[test]
    fn save_and_export_only_checkpoint_a_successful_replacement() {
        use crate::render::image_pass::decode_image_file;
        use std::fs;

        let dir = crate::files::test_dir();
        let source = dir.join("фото.png");
        let copy = dir.join("copy.png");
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(test_edit().img);
        ed.export_to(source.clone(), ExportFormat::Png, 90, false);
        finish_worker(&mut ed, true);
        let before = fs::read(&source).unwrap();
        ed.pass().set_decoded(decode_image_file(&source).unwrap());
        ed.transform(Orientation::rotated_cw);
        finish_worker(&mut ed, true);
        ed.export_to(copy.clone(), ExportFormat::Png, 90, false);
        finish_worker(&mut ed, true);
        assert!(ed.is_dirty());
        let exported = fs::read(&copy).unwrap();
        let decoded = decode_image_file(&copy).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 3));
        ed.export_to(copy.clone(), ExportFormat::Png, 90, false);
        finish_worker(&mut ed, false);
        assert!(ed.is_dirty());
        assert_eq!(fs::read(&copy).unwrap(), exported);
        assert_eq!(fs::read(&source).unwrap(), before);

        ed.save_direct();
        finish_worker(&mut ed, true);
        assert!(!ed.is_dirty());
        assert_eq!(fs::read(&source).unwrap(), exported);
        ed.undo();
        assert!(ed.is_dirty());
        fs::write(&source, b"external edit").unwrap();
        ed.save_direct();
        finish_worker(&mut ed, false);
        assert!(ed.is_dirty());
        assert_eq!(fs::read(&source).unwrap(), b"external edit");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_proxy_preserves_original_and_later_edits() {
        let dir = crate::files::test_dir();
        let path = dir.join("photo.png");
        std::fs::write(&path, b"old").unwrap();
        let mut full = test_edit().img;
        full.path = path.display().to_string();
        full.file_version = Some(crate::files::FileVersion::read(&path).unwrap());
        let mut proxy = full.clone();
        proxy.is_proxy = true;
        proxy.proxy_width = 1;
        proxy.proxy_height = 1;
        proxy.pixels = Arc::new(Pixels::U8(vec![0; 4]));
        let renderer = Rc::new(RefCell::new(Renderer::new()));
        let editor = ImageEditor::new(renderer, slint::Weak::default(), Rc::default());
        let mut ed = editor.borrow_mut();
        ed.pass().set_decoded(proxy);
        ed.push_undo();
        ed.pass().set_color(ColorAdjustment {
            brightness: 0.1,
            ..Default::default()
        });
        let saved = ed.pass().edit_snapshot();
        ed.saving = saved;
        ed.push_undo();
        ed.pass().set_color(ColorAdjustment {
            brightness: 0.3,
            ..Default::default()
        });
        std::fs::write(&path, b"replacement").unwrap();
        full.file_version = Some(crate::files::FileVersion::read(&path).unwrap());
        ed.record_saved(&full);
        assert!(ed.is_dirty());
        assert!(!ed.pass().edit_snapshot().unwrap().img.is_proxy);
        ed.undo();
        assert!(!ed.is_dirty());
        ed.undo();
        let restored = ed.pass().edit_snapshot().unwrap().img;
        assert!(Arc::ptr_eq(&restored.pixels, &full.pixels));
        assert_eq!(restored.file_version, full.file_version);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn history_counts_shared_pixels_once_and_keeps_latest_step() {
        let snap = test_edit();
        let mut history = vec![test_edit(), snap.clone(), snap.clone()];
        trim_history(&mut history, 24);
        assert_eq!(history.len(), 2);
        assert!(Arc::ptr_eq(&history[0].img.pixels, &snap.img.pixels));
        trim_history(&mut history, 1);
        assert_eq!(history.len(), 1);
        assert!(Arc::ptr_eq(&history[0].img.pixels, &snap.img.pixels));
    }

    #[test]
    fn save_requires_exact_path_format_and_matching_source() {
        use std::path::Path;
        assert_eq!(image_format(Path::new("photo")), None);
        assert_eq!(image_format(Path::new("photo.qoi")), None);
        assert_eq!(
            image_format(Path::new("photo.JPEG")),
            Some(ExportFormat::Jpeg)
        );
        assert_eq!(direct_format(Path::new("photo.qoi"), "QOI"), None);
        assert_eq!(direct_format(Path::new("photo.png"), "QOI"), None);
        assert_eq!(
            direct_format(Path::new("photo.PNG"), "PNG"),
            Some(ExportFormat::Png)
        );
    }
}
