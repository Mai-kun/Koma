//! `PlaceboContext`: RAII-контекст libplacebo — `pl_log` -> `pl_opengl` ->
//! `pl_gpu` -> `pl_renderer` (порядок уничтожения: инвариант AGENT.md №5).

use core::ffi::{CStr, c_char, c_int, c_void};

use super::placebo;

/// Символический цвет пустого состояния и letterbox: `#0F0F14`.
pub const CLEAR_COLOR: [f32; 4] = [0.06, 0.06, 0.08, 1.0];

/// C-коллбэк `pl_log_params.log_cb` -> `tracing`.
///
/// Вызывается libplacebo из произвольных потоков, состояния не несёт.
unsafe extern "C" fn placebo_log_cb(
    _log_priv: *mut c_void,
    level: placebo::pl_log_level,
    msg: *const c_char,
) {
    if msg.is_null() {
        return;
    }
    // SAFETY: msg — валидная C-строка из libplacebo на время вызова.
    let msg = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    match level {
        placebo::pl_log_level_PL_LOG_FATAL | placebo::pl_log_level_PL_LOG_ERR => {
            tracing::error!(target: "libplacebo", "{msg}")
        }
        placebo::pl_log_level_PL_LOG_WARN => tracing::warn!(target: "libplacebo", "{msg}"),
        placebo::pl_log_level_PL_LOG_INFO => tracing::info!(target: "libplacebo", "{msg}"),
        placebo::pl_log_level_PL_LOG_DEBUG => tracing::debug!(target: "libplacebo", "{msg}"),
        _ => tracing::trace!(target: "libplacebo", "{msg}"),
    }
}

/// Обёртка для `proc_ctx`: указатель на конкретный Sized-тип — тонкий указатель,
/// безопасно кастуется в обе стороны.
struct ProcCtx<'a> {
    loader: &'a dyn Fn(&CStr) -> *const c_void,
}

/// Адаптер `pl_opengl_params.get_proc_addr_ex` -> замыкание Slint
/// (`GraphicsAPI::NativeOpenGL.get_proc_address`).
///
/// SAFETY-инвариант: libplacebo резолвит все GL-функции **жадно**, внутри
/// `pl_opengl_create`; после возврата коллбэк не вызывается (контракт
/// libplacebo: loader используется только при создании `pl_opengl`).
unsafe extern "C" fn get_proc_addr_trampoline(
    proc_ctx: *mut c_void,
    procname: *const c_char,
) -> placebo::pl_voidfunc_t {
    // SAFETY: the caller keeps the loader alive throughout GL initialization.
    unsafe {
        let ctx = &*(proc_ctx as *const ProcCtx<'_>);
        let name = CStr::from_ptr(procname);
        let ptr = (ctx.loader)(name);
        // pl_voidfunc_t = Option<unsafe extern "C" fn()>; библиотека приводит
        // указатель к реальному прототипу по имени (как любой GL-loader).
        core::mem::transmute::<*const c_void, placebo::pl_voidfunc_t>(ptr)
    }
}

/// RAII libplacebo: log -> opengl -> gpu -> renderer.
pub struct PlaceboContext {
    log: placebo::pl_log,
    gl: placebo::pl_opengl,
    pub gpu: placebo::pl_gpu,
    pub renderer: placebo::pl_renderer,
}

impl PlaceboContext {
    /// Хэндл `pl_log` (для независимых подсистем: `pl_icc_open`).
    pub fn log(&self) -> placebo::pl_log {
        self.log
    }

    /// Создание контекста. Вызывается из `RenderingState::RenderingSetup`,
    /// когда GL-контекст Slint current (оттуда же приходит GL-loader).
    pub fn new(get_proc_address: &dyn Fn(&CStr) -> *const c_void) -> anyhow::Result<Self> {
        tracing::info!(target: "render", api_ver = placebo::PL_API_VER, "инициализация libplacebo");

        let log_params = placebo::pl_log_params {
            log_cb: Some(placebo_log_cb),
            log_priv: core::ptr::null_mut(),
            // PL_LOG_DEBUG: все сообщения libplacebo идут в tracing на уровне
            // debug — при RUST_LOG=info фильтруются, при RUST_LOG=debug доступны
            // полностью (диагностика форматов/рендера). `debug: true` ниже
            // включает ещё и GL_KHR_debug.
            log_level: if std::env::var_os("KOMA_PL_TRACE").is_some() {
                placebo::pl_log_level_PL_LOG_TRACE
            } else {
                placebo::pl_log_level_PL_LOG_DEBUG
            },
        };
        // SAFETY: `placebo_log_cb` — глобальный C-коллбэк без состояния.
        let log = unsafe { placebo::pl_log_create(placebo::PL_API_VER as c_int, &log_params) };
        anyhow::ensure!(!log.is_null(), "pl_log_create вернул NULL");
        crate::prof::mark_once("render: pl_log_create");

        let mut ctx = Self {
            log,
            gl: core::ptr::null_mut(),
            gpu: core::ptr::null_mut(),
            renderer: core::ptr::null_mut(),
        };
        // libplacebo resolves GL functions synchronously in pl_opengl_create.
        // Keep the address stable through the call without extending Slint's borrow.
        let proc_ctx = Box::new(ProcCtx {
            loader: get_proc_address,
        });
        let params = placebo::pl_opengl_params {
            get_proc_addr_ex: Some(get_proc_addr_trampoline),
            proc_ctx: core::ptr::from_ref(&*proc_ctx).cast_mut().cast(),
            debug: true,
            allow_software: false,
            ..Zeroed::zeroed()
        };
        let gl = unsafe { placebo::pl_opengl_create(log, &params) };
        ctx.gl = gl;
        anyhow::ensure!(!gl.is_null(), "pl_opengl_create вернул NULL");
        crate::prof::mark_once("render: pl_opengl_create (жадное разрешение GL-символов)");

        // pl_opengl_t хранит pl_gpu первым полем (opengl.h) — забираем оттуда.
        // SAFETY: разыменование валидного `pl_opengl`, полей не изменяем.
        let gpu = unsafe { (*gl).gpu };
        anyhow::ensure!(!gpu.is_null(), "pl_opengl: pl_gpu недоступен");

        ctx.gpu = gpu;
        let renderer = unsafe { placebo::pl_renderer_create(log, gpu) };
        ctx.renderer = renderer;
        anyhow::ensure!(!renderer.is_null(), "pl_renderer_create вернул NULL");
        crate::prof::mark_once("render: pl_renderer_create");

        // SAFETY: только чтение полей для лога.
        let (major, minor) = unsafe { ((*gl).major, (*gl).minor) };
        tracing::info!(target: "render", major, minor, "libplacebo: GL-бэкенд и renderer готовы");

        Ok(ctx)
    }
}

impl Drop for PlaceboContext {
    fn drop(&mut self) {
        // Порядок: renderer -> opengl -> log. `pl_tex`-объекты уничтожаются
        // до этого — см. порядок полей `Renderer` и `ImagePass::destroy`.
        // SAFETY: единственный владелец всех трёх хэндлов.
        unsafe {
            if !self.renderer.is_null() {
                placebo::pl_renderer_destroy(&mut self.renderer);
            }
            if !self.gl.is_null() {
                placebo::pl_opengl_destroy(&mut self.gl);
            }
            placebo::pl_log_destroy(&mut self.log);
        }
        tracing::info!(target: "render", "libplacebo: контекст уничтожен");
    }
}

/// Zero-инициализация C-структур bindgen без `Default`.
trait Zeroed: Copy {
    fn zeroed() -> Self {
        // SAFETY: тип — POD-структура C ABI; libplacebo допускает
        // zero-инициализацию с явным заполнением обязательных полей.
        unsafe { core::mem::zeroed() }
    }
}
impl Zeroed for placebo::pl_opengl_params {}
