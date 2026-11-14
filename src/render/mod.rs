//! Рендер-пайплайн: libplacebo (видео/изображения) под Slint-UI (FemtoVG).
//!
//! Все вызовы libplacebo выполняются в `RenderingState::BeforeRendering` и
//! обязаны оборачиваться в `GlStateGuard` (сохранение/восстановление состояния
//! OpenGL), см. AGENT.md, инвариант 1.

pub mod context;
pub mod gl_state;
pub mod image_edit;
pub mod image_pass;
pub mod video_pass;

use core::ffi::CStr;
use std::ffi::CString;

use glow::HasContext;
use slint::GraphicsAPI;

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

/// Рендерер underlay: владеет libplacebo-контекстом и пассами.
///
/// Живёт в `Rc<RefCell<_>>` UI-потока и подключается через
/// `slint::Window::set_rendering_notifier`.
pub struct Renderer {
    // Порядок полей = порядок Drop: текстуры пассов должны быть уничтожены
    // ДО pl_renderer/pl_opengl/pl_log (инвариант AGENT.md №5).
    image_pass: image_pass::ImagePass,
    video_pass: video_pass::VideoPass,
    ctx: Option<context::PlaceboContext>,
    gl: Option<glow::Context>,
    first_underlay_logged: bool,
    /// Первый `AfterRendering` обработан (breakdown старта напечатан).
    first_frame_done: bool,
    /// Диагностика KOMA_DUMP=путь.png: выгрузить underlay-кадр (без UI) в PNG.
    /// Cell — maybe_dump не требует &mut self (gl/ctx заимствуют Renderer).
    dump_path: std::cell::Cell<Option<std::path::PathBuf>>,
    /// Сколько кадров ещё пропустить перед выгрузкой (устаканить рендер).
    dump_frames: std::cell::Cell<u32>,
}

impl Renderer {
    pub fn new() -> Self {
        // Диагностика: KOMA_DUMP=путь.png — glReadPixels underlay-кадра в PNG
        // и завершение процесса (автоматическая проверка трансформаций).
        // KOMA_DUMP_FRAME=N — пропуск N кадров перед выгрузкой (по умолчанию 2).
        let dump_path = std::env::var("KOMA_DUMP").ok().map(std::path::PathBuf::from);
        let dump_frames = std::env::var("KOMA_DUMP_FRAME")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(2);
        if dump_path.is_some() {
            tracing::info!(target: "render", frames = dump_frames, "KOMA_DUMP: выгрузка кадра включена");
        }
        Self {
            image_pass: image_pass::ImagePass::new(),
            video_pass: video_pass::VideoPass::new(),
            ctx: None,
            gl: None,
            first_underlay_logged: false,
            first_frame_done: false,
            dump_path: std::cell::Cell::new(dump_path),
            dump_frames: std::cell::Cell::new(dump_frames),
        }
    }

    /// Пасс изображений: приём декодированных кадров и статус для UI.
    pub fn image_pass_mut(&mut self) -> &mut image_pass::ImagePass {
        &mut self.image_pass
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
            slint::RenderingState::AfterRendering => {
                // Первый завершённый кадр: печатаем breakdown холодного
                // старта (профайлер сам гарантирует однократность).
                if !self.first_frame_done {
                    self.first_frame_done = true;
                    crate::prof::mark("render: первый AfterRendering (кадр завершён)");
                    crate::prof::print_summary_once();
                }
            }
            _ => {}
        }
    }

    fn setup(&mut self, api: &GraphicsAPI) {
        let GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
            tracing::error!(target: "render", api = ?api, "libplacebo требует NativeOpenGL (renderer-femtovg)");
            return;
        };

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
        let mut max_tex_size = u32::try_from(queried.max(0)).unwrap_or(0);
        // Тестовый оверрайд: KOMA_MAX_TEX=<N> позволяет проверить тайлинг
        // на GPU с большим лимитом (диагностика, на прод не влияет).
        if let Ok(n) = std::env::var("KOMA_MAX_TEX").map(|v| v.parse::<u32>()) {
            match n {
                Ok(v) if v > 0 => {
                    tracing::info!(target: "render", override = v, "KOMA_MAX_TEX");
                    max_tex_size = v;
                }
                _ => tracing::warn!(target: "render", "KOMA_MAX_TEX задан некорректно, игнорируется"),
            }
        }
        self.image_pass.set_max_tex_size(max_tex_size);
        tracing::info!(target: "render", max_tex_size, "GL_MAX_TEXTURE_SIZE");

        match context::PlaceboContext::new(&|name: &CStr| get_proc_address(name)) {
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
        let (Some(gl), Some(ctx)) = (&self.gl, &self.ctx) else {
            if !self.first_underlay_logged {
                self.first_underlay_logged = true;
                tracing::warn!(target: "render", "BeforeRendering без libplacebo-контекста: рендер недоступен");
            }
            return;
        };

        // Видео активно — рендерим его (кадры из очереди, A/V-синхронизация);
        // иначе — пасс изображений/обложек.
        if self.video_pass.has_video() {
            match self.video_pass.render(ctx, gl) {
                Ok(true) => {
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

        // Диагностическая выгрузка — после рендера (заимствований self нет).
        self.maybe_dump(gl);
    }

    /// Диагностическая выгрузка underlay-кадра (KOMA_DUMP): glReadPixels
    /// backbuffer'а ДО отрисовки FemtoVG-UI (только слой libplacebo) → PNG →
    /// завершение процесса. Диагностика трансформаций, на прод не влияет.
    fn maybe_dump(&self, gl: &glow::Context) {
        if self.dump_frames.get() > 0 {
            self.dump_frames.set(self.dump_frames.get() - 1);
            return;
        }
        let Some(path) = self.dump_path.take() else { return };

        // SAFETY: контекст current в BeforeRendering; чтение backbuffer'а
        // текущего FBO.
        let (w, h, pixels) = unsafe {
            let mut vp = [0i32; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut vp);
            let (w, h) = (vp[2] as usize, vp[3] as usize);
            let mut pixels = vec![0u8; w * h * 4];
            gl.read_pixels(0, 0, vp[2], vp[3], glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(pixels.as_mut_slice())));
            (w as u32, h as u32, pixels)
        };
        // GL читает снизу вверх — переворачиваем строки (верх-низ).
        let stride = w as usize * 4;
        let mut flipped = vec![0u8; pixels.len()];
        for (i, row) in pixels.chunks_exact(stride).enumerate() {
            let dst_row = (h as usize - 1 - i) * stride;
            flipped[dst_row..dst_row + stride].copy_from_slice(row);
        }
        let img = zune_image::image::Image::from_u8(
            &flipped,
            w as usize,
            h as usize,
            zune_core::colorspace::ColorSpace::RGBA,
        );
        match img.save_to(&path, zune_image::codecs::ImageFormat::PNG) {
            Ok(()) => {
                tracing::info!(target: "render", path = %path.display(), w, h, "KOMA_DUMP: кадр выгружен");
            }
            Err(err) => {
                tracing::error!(target: "render", error = %err, "KOMA_DUMP: не удалось записать PNG");
            }
        }
        let _ = slint::quit_event_loop();
    }

    fn teardown(&mut self) {
        // pl_tex -> pl_renderer -> pl_opengl -> pl_log (порядок полей + Drop).
        self.image_pass.destroy_tex();
        self.video_pass.destroy_tex();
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
