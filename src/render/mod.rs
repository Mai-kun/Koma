//! Рендер-пайплайн: libplacebo (видео/изображения) под Slint-UI (FemtoVG).
//!
//! Все вызовы libplacebo выполняются в `RenderingState::BeforeRendering` и
//! обязаны оборачиваться в `GlStateGuard` (сохранение/восстановление состояния
//! OpenGL), см. AGENT.md, инвариант 1.

pub mod context;
pub mod gfx;
pub mod gl_state;
pub mod image_edit;
pub mod image_pass;
mod stills;
pub mod video_pass;
#[cfg(windows)]
mod wic;

use core::ffi::CStr;
use std::ffi::CString;

use glow::HasContext;
use slint::{ComponentHandle, GraphicsAPI};

/// Сгенерированные bindgen-биндинги libplacebo (единый `build.rs`).
///
/// Точные C-сигнатуры сверять только здесь или в заголовках системы,
/// не по памяти (AGENT.md, инвариант 5).
#[allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    dead_code
)]
pub mod placebo {
    include!(concat!(env!("OUT_DIR"), "/placebo_bindings.rs"));
}

/// Явный режим активного медиа: гарантирует, что при смене вида контента
/// (видео → фото/аудио) старый пасс очищается — иначе после видео на экране
/// оставался последний кадр (баг этапа 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveMediaMode {
    /// Ничего не открыто (старт, неподдерживаемый файл).
    #[default]
    Empty,
    /// Изображение или обложка аудио.
    Image,
    /// Видео-сессия подключена.
    Video,
}

/// Рендерер underlay: владеет libplacebo-контекстом и пассами.
///
/// Живёт в `Rc<RefCell<_>>` UI-потока и подключается через
/// `slint::Window::set_rendering_notifier`.
pub struct Renderer {
    // Порядок полей = порядок Drop: текстуры пассов должны быть уничтожены
    // ДО pl_renderer/pl_opengl/pl_log (инвариант AGENT.md №5).
    image_pass: image_pass::ImagePass,
    video_pass: video_pass::VideoPass,
    mode: ActiveMediaMode,
    ctx: Option<context::PlaceboContext>,
    dither: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    gl: Option<glow::Context>,
    pub(crate) graphics: Option<(String, String)>,
    first_underlay_logged: bool,
    /// Первый `AfterRendering` обработан (breakdown старта напечатан).
    first_frame_done: bool,
    first_media_done: bool,
    /// Слабая ссылка на окно: чтение геометрии стеклянных панелей и
    /// обновление индикатора масштаба (UI-поток, BeforeRendering).
    ui: Option<slint::Weak<crate::MainWindow>>,
    /// Последний отправленный в UI процент масштаба (защита от перерисовок).
    last_zoom_percent: i32,
    /// Диагностика KOMA_DUMP=путь.png: выгрузить underlay-кадр (без UI) в PNG.
    /// Cell — maybe_dump не требует &mut self (gl/ctx заимствуют Renderer).
    dump_path: std::cell::Cell<Option<std::path::PathBuf>>,
    /// Сколько кадров ещё пропустить перед выгрузкой (устаканить рендер).
    dump_frames: std::cell::Cell<u32>,
    /// Диагностика KOMA_DUMP_UI=путь.png: выгрузить финальный кадр с UI (AfterRendering) в PNG.
    dump_ui_path: std::cell::Cell<Option<std::path::PathBuf>>,
    dump_ui_frames: std::cell::Cell<u32>,
}

impl Renderer {
    pub fn prepare_video(&mut self) {
        self.dither = context::start_dither();
    }

    pub fn new() -> Self {
        // Диагностика: KOMA_DUMP=путь.png — glReadPixels underlay-кадра в PNG
        // и завершение процесса (автоматическая проверка трансформаций).
        // KOMA_DUMP_FRAME=N — пропуск N кадров перед выгрузкой (по умолчанию 2).
        let dump_path = std::env::var("KOMA_DUMP")
            .ok()
            .map(std::path::PathBuf::from);
        let dump_frames = std::env::var("KOMA_DUMP_FRAME")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(2);
        if dump_path.is_some() {
            tracing::info!(target: "render", frames = dump_frames, "KOMA_DUMP: выгрузка кадра включена");
        }
        let dump_ui_path = std::env::var("KOMA_DUMP_UI")
            .ok()
            .map(std::path::PathBuf::from);
        let dump_ui_frames = std::env::var("KOMA_DUMP_UI_FRAME")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(4);
        if dump_ui_path.is_some() {
            tracing::info!(target: "render", frames = dump_ui_frames, "KOMA_DUMP_UI: выгрузка кадра UI включена");
        }
        Self {
            image_pass: image_pass::ImagePass::new(),
            video_pass: video_pass::VideoPass::new(),
            mode: ActiveMediaMode::Empty,
            ctx: None,
            dither: None,
            gl: None,
            graphics: None,
            first_underlay_logged: false,
            first_frame_done: false,
            first_media_done: false,
            ui: None,
            last_zoom_percent: -1,
            dump_path: std::cell::Cell::new(dump_path),
            dump_frames: std::cell::Cell::new(dump_frames),
            dump_ui_path: std::cell::Cell::new(dump_ui_path),
            dump_ui_frames: std::cell::Cell::new(dump_ui_frames),
        }
    }

    /// Слабая ссылка на окно (геометрия стекла + индикатор масштаба).
    pub fn set_ui(&mut self, ui: slint::Weak<crate::MainWindow>) {
        self.ui = Some(ui);
    }

    /// Пасс изображений: приём декодированных кадров и статус для UI.
    pub fn image_pass_mut(&mut self) -> &mut image_pass::ImagePass {
        &mut self.image_pass
    }

    /// Явная смена режима активного медиа (UI-поток, при открытии файла).
    ///
    /// Гарантирует чистый переход: оба пасса очищаются от «чужого» контента,
    /// остаточный кадр предыдущего режима не остаётся на экране.
    pub fn set_media_mode(&mut self, mode: ActiveMediaMode) {
        if mode == self.mode {
            return;
        }
        tracing::info!(target: "render", from = ?self.mode, to = ?mode, "смена режима медиа");
        match mode {
            ActiveMediaMode::Empty => {
                self.image_pass.clear();
                self.video_pass.clear();
            }
            ActiveMediaMode::Image => {
                // Остаточный кадр видео обязан исчезнуть — иначе после
                // открытия фото рендер продолжал показывать видео.
                self.video_pass.clear();
            }
            ActiveMediaMode::Video => {
                // Смена видео на видео: обложка/фото предыдущего трека.
                self.image_pass.clear();
            }
        }
        self.mode = mode;
    }

    /// Пасс изображений (только чтение: снимок характеристик для панели «ⓘ»).
    pub fn image_pass(&self) -> &image_pass::ImagePass {
        &self.image_pass
    }

    /// Пасс видео: подключение очереди кадров видеосессии и A/V-синхронизация.
    pub fn video_pass_mut(&mut self) -> &mut video_pass::VideoPass {
        &mut self.video_pass
    }

    /// Пасс видео (только чтение: текст субтитров для UI).
    pub fn video_pass(&self) -> &video_pass::VideoPass {
        &self.video_pass
    }

    /// Есть ли изображение для рендера (UI: курсор grab, HUD).
    pub fn has_image(&self) -> bool {
        self.image_pass.has_image()
    }

    /// Очистить изображение (например, обложку аудиотрека).
    pub fn clear_image(&mut self) {
        self.image_pass.clear();
    }

    /// Плавный зум колесом к курсору (`cx`/`cy` — физические пиксели окна).
    pub fn zoom_at(&mut self, factor: f32, cx: f32, cy: f32) {
        self.image_pass.zoom_at(factor, cx, cy);
    }

    /// Панорамирование перетаскиванием (физические пиксели).
    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        self.image_pass.pan_by(dx, dy);
    }

    /// Сброс вида (двойной клик).
    pub fn reset_view(&mut self) {
        self.image_pass.reset_view();
    }

    /// Коллбэк `set_rendering_notifier`: выполняется на UI-потоке с current
    /// GL-контекстом (для femtovg-бэкенда).
    pub fn notify(&mut self, state: slint::RenderingState, api: &GraphicsAPI) {
        match state {
            slint::RenderingState::RenderingSetup => self.setup(api),
            slint::RenderingState::BeforeRendering => self.render_underlay(),
            slint::RenderingState::RenderingTeardown => self.teardown(),
            // Завершённый кадр (включая UI-слой FemtoVG поверх underlay).
            slint::RenderingState::AfterRendering => {
                self.video_pass.after_rendering();
                let first = !self.first_frame_done;
                if first {
                    self.first_frame_done = true;
                    crate::prof::mark("render: первый AfterRendering (кадр завершён)");
                }
                if self.first_underlay_logged && self.ctx.is_some() && !self.first_media_done {
                    self.first_media_done = true;
                    crate::prof::mark("render: first media AfterRendering");
                }
                if first {
                    crate::prof::print_summary_once();
                }
                self.maybe_dump_ui();
            }
            _ => {}
        }
    }

    fn setup(&mut self, api: &GraphicsAPI) {
        let GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
            tracing::error!(target: "render", api = ?api, "libplacebo требует NativeOpenGL (renderer-femtovg)");
            return;
        };

        crate::prof::mark_once("render: begin RenderingSetup");
        // glow: жадно резолвим все указатели сразу (замыкание Slint валидно
        // только внутри этого коллбэка).
        // SAFETY: GL-контекст current на этом потоке в RenderingSetup.
        let gl = unsafe {
            glow::Context::from_loader_function(|name: &str| {
                let c = CString::new(name).expect("имя GL-функции без NUL");
                get_proc_address(c.as_c_str())
            })
        };
        crate::prof::mark_once("render: glow-контекст готов (RenderingSetup)");

        // Лимит текстур контекста — для тайлинга изображений больше текстуры.
        // SAFETY: константный запрос состояния, контекст current.
        let queried = unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) };
        // SAFETY: query this actual current context once, with no later GL calls from Settings.
        self.graphics = Some(unsafe {
            (
                gl.get_parameter_string(glow::RENDERER),
                gl.get_parameter_string(glow::VERSION),
            )
        });
        let mut max_tex_size = u32::try_from(queried.max(0)).unwrap_or(0);
        // Тестовый оверрайд: KOMA_MAX_TEX=<N> позволяет проверить тайлинг
        // на GPU с большим лимитом (диагностика, на прод не влияет).
        if let Ok(n) = std::env::var("KOMA_MAX_TEX").map(|v| v.parse::<u32>()) {
            match n {
                Ok(v) if v > 0 => {
                    tracing::info!(target: "render", override = v, "KOMA_MAX_TEX");
                    max_tex_size = v;
                }
                _ => {
                    tracing::warn!(target: "render", "KOMA_MAX_TEX задан некорректно, игнорируется")
                }
            }
        }
        self.image_pass.set_max_tex_size(max_tex_size);
        tracing::info!(target: "render", max_tex_size, "GL_MAX_TEXTURE_SIZE");

        let dither = self.dither.take().and_then(|rx| rx.try_recv().ok());
        match context::PlaceboContext::new(&|name: &CStr| get_proc_address(name), dither) {
            Ok(ctx) => {
                self.gl = Some(gl);
                self.ctx = Some(ctx);
            }
            Err(err) => {
                tracing::error!(target: "render", error = %err, "не удалось инициализировать libplacebo");
            }
        }
    }

    fn render_underlay(&mut self) {
        // Первая фаза BeforeRendering — метка профилировщика старта.
        if !self.first_underlay_logged {
            crate::prof::mark_once("render: первый BeforeRendering (underlay)");
        }
        // Стеклянные панели и индикатор масштаба — ДО разъёма gl/ctx (методы
        // берут &mut self; индикатор отрисовывает масштаб предыдущего кадра —
        // лаг в один кадр не виден).
        self.sync_glass_rects();
        self.sync_zoom_indicator();

        let (Some(gl), Some(ctx)) = (&self.gl, &self.ctx) else {
            if !self.first_underlay_logged {
                self.first_underlay_logged = true;
                tracing::warn!(target: "render", "BeforeRendering без libplacebo-контекста: рендер недоступен");
            }
            return;
        };

        self.image_pass.release_pending(gl);
        self.video_pass.release_pending(gl);

        // Видео активно — рендерим его (кадры из очереди, A/V-синхронизация);
        // иначе — пасс изображений/обложек.
        if self.video_pass.has_video() {
            match self.video_pass.render(ctx, gl) {
                Ok(true) => {
                    if !self.first_underlay_logged {
                        crate::prof::mark_once("render: first media underlay submitted");
                    }
                    self.maybe_dump(gl, &self.dump_path, &self.dump_frames);
                    if !self.first_underlay_logged {
                        self.first_underlay_logged = true;
                        tracing::info!(target: "render", "первый underlay-кадр отрисован через pl_render_image");
                    }
                }
                // Кадра пока нет — фон уже залит непрозрачным тёмным цветом.
                Ok(false) => {}
                Err(err) => {
                    tracing::error!(target: "render", error = %err, "ошибка рендера видео");
                }
            }
            return;
        }

        match self.image_pass.render(ctx, gl) {
            Ok(true) => {
                if !self.first_underlay_logged {
                    crate::prof::mark_once("render: first media underlay submitted");
                }
                self.maybe_dump(gl, &self.dump_path, &self.dump_frames);
                if !self.first_underlay_logged {
                    self.first_underlay_logged = true;
                    tracing::info!(target: "render", "первый underlay-кадр отрисован через pl_render_image");
                }
            }
            // Пустое состояние — фон уже залит непрозрачным тёмным цветом.
            Ok(false) => {}
            Err(err) => {
                tracing::error!(target: "render", error = %err, "ошибка рендера underlay");
            }
        }
    }

    /// Прямоугольники стеклянных панелей (тулбар + панель цвета + лента
    /// миниатюр) из UI-свойств → `image_pass.set_glass_rects`. Читается до
    /// рендера каждого кадра; когда тулбар скрыт — список пуст (рёндер идёт
    /// сразу на экран). Лента — отдельное условие: она не привязана к
    /// тулбару (видна и при скрытом HUD по кнопке T).
    fn sync_glass_rects(&mut self) {
        let Some(ui) = self.ui.as_ref().and_then(slint::Weak::upgrade) else {
            self.image_pass.set_glass_rects(Vec::new());
            return;
        };
        let visible = ui.get_media_mode() == 1
            && ui.get_hud_visible()
            && !ui.get_crop_open()
            && !ui.get_resize_open()
            && !ui.get_save_open()
            && !ui.get_settings_open()
            && !ui.get_info_open();
        let mut rects = Vec::new();
        let sf = ui.window().scale_factor();
        if visible {
            // Логические px → физические (y уже сверху вниз, как в UI).
            let bar = ui.get_glass_bar_rect();
            rects.push(gfx::GlassRect {
                x: bar.x * sf,
                y: bar.y * sf,
                w: bar.w * sf,
                h: bar.h * sf,
                radius: bar.radius * sf,
            });
            if ui.get_color_open() {
                let c = ui.get_glass_color_rect();
                rects.push(gfx::GlassRect {
                    x: c.x * sf,
                    y: c.y * sf,
                    w: c.w * sf,
                    h: c.h * sf,
                    radius: c.radius * sf,
                });
            }
            if ui.get_bg_open() {
                let b = ui.get_glass_bg_rect();
                rects.push(gfx::GlassRect {
                    x: b.x * sf,
                    y: b.y * sf,
                    w: b.w * sf,
                    h: b.h * sf,
                    radius: b.radius * sf,
                });
            }
            if ui.get_slideshow_running() {
                let s = ui.get_glass_slide_rect();
                rects.push(gfx::GlassRect {
                    x: s.x * sf,
                    y: s.y * sf,
                    w: s.w * sf,
                    h: s.h * sf,
                    radius: s.radius * sf,
                });
            }
            // Поповер (Трансформация/Вид/Файл): нулевой прямоугольник, когда
            // закрыт, — биндинг в main.slint ставит нули.
            let p = ui.get_glass_pop_rect();
            if p.w > 0.0 && p.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: p.x * sf,
                    y: p.y * sf,
                    w: p.w * sf,
                    h: p.h * sf,
                    radius: p.radius * sf,
                });
            }
        }
        // Лента миниатюр: размытие под ней — независимо от тулбара.
        if ui.get_media_mode() == 1 && ui.get_filmstrip_open() && !ui.get_crop_open() {
            let s = ui.get_glass_strip_rect();
            if s.w > 0.0 && s.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: s.x * sf,
                    y: s.y * sf,
                    w: s.w * sf,
                    h: s.h * sf,
                    radius: s.radius * sf,
                });
            }
        }
        // Аудио-режим: стеклянный тулбар, поповер скорости, панель эквалайзера, редактор и модалки.
        if ui.get_media_mode() == 2 && !ui.get_settings_open() && !ui.get_info_open() {
            let bar = ui.get_glass_audio_bar_rect();
            if bar.w > 0.0 && bar.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: bar.x * sf,
                    y: bar.y * sf,
                    w: bar.w * sf,
                    h: bar.h * sf,
                    radius: bar.radius * sf,
                });
            }
            let spd = ui.get_glass_audio_speed_rect();
            if spd.w > 0.0 && spd.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: spd.x * sf,
                    y: spd.y * sf,
                    w: spd.w * sf,
                    h: spd.h * sf,
                    radius: spd.radius * sf,
                });
            }
            let eq = ui.get_glass_audio_eq_rect();
            if eq.w > 0.0 && eq.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: eq.x * sf,
                    y: eq.y * sf,
                    w: eq.w * sf,
                    h: eq.h * sf,
                    radius: eq.radius * sf,
                });
            }
            let edit = ui.get_glass_audio_edit_rect();
            if edit.w > 0.0 && edit.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: edit.x * sf,
                    y: edit.y * sf,
                    w: edit.w * sf,
                    h: edit.h * sf,
                    radius: edit.radius * sf,
                });
            }
            let exp = ui.get_glass_audio_export_rect();
            if exp.w > 0.0 && exp.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: exp.x * sf,
                    y: exp.y * sf,
                    w: exp.w * sf,
                    h: exp.h * sf,
                    radius: exp.radius * sf,
                });
            }
            let tags = ui.get_glass_audio_tags_rect();
            if tags.w > 0.0 && tags.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: tags.x * sf,
                    y: tags.y * sf,
                    w: tags.w * sf,
                    h: tags.h * sf,
                    radius: tags.radius * sf,
                });
            }
            // Боковая панель «Треки»: собственное стекло (как лента миниатюр).
            let list = ui.get_glass_audio_list_rect();
            if list.w > 0.0 && list.h > 0.0 {
                rects.push(gfx::GlassRect {
                    x: list.x * sf,
                    y: list.y * sf,
                    w: list.w * sf,
                    h: list.h * sf,
                    radius: list.radius * sf,
                });
            }
        }
        self.image_pass.set_glass_rects(rects);
    }

    /// Индикатор масштаба: физический масштаб отображения (пиксель окна на
    /// пиксель изображения) в процентах, 100% в режиме 1:1. Обновляется
    /// ТОЛЬКО при изменении значения (иначе каждый кадр просил перерисовку).
    fn sync_zoom_indicator(&mut self) {
        let Some(ui) = self.ui.as_ref().and_then(slint::Weak::upgrade) else {
            return;
        };
        let Some((_, _, scale)) = self.image_pass.display_mapping() else {
            return;
        };
        let percent = (scale * 100.0).round().clamp(1.0, 25_600.0) as i32;
        if percent != self.last_zoom_percent {
            self.last_zoom_percent = percent;
            ui.set_zoom_percent(percent);
        }
    }

    fn maybe_dump_ui(&self) {
        if let Some(gl) = &self.gl {
            self.maybe_dump(gl, &self.dump_ui_path, &self.dump_ui_frames);
        }
    }

    /// Diagnostic-only readback. Encoding and file I/O belong to the worker.
    fn maybe_dump(
        &self,
        gl: &glow::Context,
        destination: &std::cell::Cell<Option<std::path::PathBuf>>,
        skip: &std::cell::Cell<u32>,
    ) {
        if skip.get() > 0 {
            skip.set(skip.get() - 1);
            return;
        }
        let Some(path) = destination.take() else {
            return;
        };
        let capture = gl_state::GlStateGuard::new(gl).read_rgba();
        std::thread::spawn(move || {
            use std::io::Write;
            use zune_image::traits::EncoderTrait;
            let save = || -> anyhow::Result<()> {
                let (w, h, pixels) = capture?;
                let mut flipped = Vec::with_capacity(pixels.len());
                for row in pixels.rchunks_exact(w as usize * 4) {
                    flipped.extend_from_slice(row);
                }
                let img = zune_image::image::Image::from_u8(
                    &flipped,
                    w as usize,
                    h as usize,
                    zune_core::colorspace::ColorSpace::RGBA,
                );
                let mut png = Vec::new();
                zune_image::codecs::png::PngEncoder::new()
                    .encode(&img, &mut png)
                    .map_err(|e| anyhow::anyhow!("PNG: {e}"))?;
                std::fs::File::create_new(&path)?.write_all(&png)?;
                Ok(())
            };
            match save() {
                Ok(()) => {
                    tracing::info!(target: "render", path = %path.display(), "PNG capture saved")
                }
                Err(err) => {
                    tracing::error!(target: "render", path = %path.display(), error = %err, "PNG capture failed")
                }
            }
            let _ = slint::quit_event_loop();
        });
    }

    fn teardown(&mut self) {
        // pl_tex -> pl_renderer -> pl_opengl -> pl_log (порядок полей + Drop).
        // GL-ресурсы стекла (FBO/программы/VAO) — наши собственные объекты,
        // не pl_tex: уничтожаются напрямую в контексте до pl_opengl_destroy.
        if let Some(gl) = &self.gl {
            self.image_pass.destroy_gfx(gl);
            // GL-ресурсы цветокоррекции видео (FBO/программы/VAO) — тоже
            // собственные объекты, уничтожаются до pl_opengl_destroy.
            // SAFETY: контекст current.
            unsafe { self.video_pass.destroy_gfx(gl) };
        }
        self.image_pass.teardown();
        self.video_pass.destroy_tex();
        self.mode = ActiveMediaMode::Empty;
        self.ctx = None;
        self.gl = None;
        self.first_underlay_logged = false;
        tracing::info!(target: "render", "графические ресурсы освобождены (RenderingTeardown)");
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}
