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
struct ProcCtx {
    loader: &'static dyn Fn(&CStr) -> *const c_void,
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
    // SAFETY: proc_ctx указывает на `ProcCtx`, утёкший в кучу через
    // `Box::leak` (живёт до конца процесса — намеренно, см. `new`);
    // procname — валидная C-строка на время вызова.
    unsafe {
        let ctx = &*(proc_ctx as *const ProcCtx);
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
        let log = unsafe { placebo::pl_log_create_387(placebo::PL_API_VER as c_int, &log_params) };
        anyhow::ensure!(!log.is_null(), "pl_log_create вернул NULL");
        crate::prof::mark_once("render: pl_log_create");

        let params = {
            // Трансмутация `'a`-ссылки в `'static` — единственный способ
            // передать trait object через C-коллбэк. Фактически безопасно:
            // Slint гарантирует валидность `get_proc_address` на время
            // коллбэка `set_rendering_notifier`, а libplacebo вызывает loader
            // только внутри `pl_opengl_create` (жадное разрешение символов).
            // Fat pointer копируется как есть — без промежуточного стекового
            // замыкания, чьё время жизни короче заявленного.
            let loader: &'static dyn Fn(&CStr) -> *const c_void =
                unsafe { core::mem::transmute(get_proc_address) };
            // `Box::leak`: ProcCtx обязан гарантированно пережить вызов
            // `pl_opengl_create`. Стековая локаль здесь неприемлема: на этой
            // конфигурации rustc/LLVM удалял запись её содержимого перед
            // вызовом (segfault в release при первом же вызове loader'а).
            // Утечка ~24 байт на RenderingSetup — осознанный компромисс.
            let proc_ctx: &'static ProcCtx = Box::leak(Box::new(ProcCtx { loader }));
            placebo::pl_opengl_params {
                get_proc_addr_ex: Some(get_proc_addr_trampoline),
                proc_ctx: proc_ctx as *const ProcCtx as *mut c_void,
                debug: true,
                allow_software: false,
                ..Zeroed::zeroed()
            }
        };
        // SAFETY: `params` живёт до конца вызова; `proc_ctx` — до конца процесса.
        let gl = unsafe { placebo::pl_opengl_create(log, &params) };
        anyhow::ensure!(!gl.is_null(), "pl_opengl_create вернул NULL");
        crate::prof::mark_once("render: pl_opengl_create (жадное разрешение GL-символов)");

        // pl_opengl_t хранит pl_gpu первым полем (opengl.h) — забираем оттуда.
        // SAFETY: разыменование валидного `pl_opengl`, полей не изменяем.
        let gpu = unsafe { (*gl).gpu };
        anyhow::ensure!(!gpu.is_null(), "pl_opengl: pl_gpu недоступен");

        let renderer = unsafe { placebo::pl_renderer_create(log, gpu) };
        anyhow::ensure!(!renderer.is_null(), "pl_renderer_create вернул NULL");
        crate::prof::mark_once("render: pl_renderer_create");

        // SAFETY: только чтение полей для лога.
        let (major, minor) = unsafe { ((*gl).major, (*gl).minor) };
        tracing::info!(target: "render", major, minor, "libplacebo: GL-бэкенд и renderer готовы");

        Ok(Self {
            log,
            gl,
            gpu,
            renderer,
        })
    }
}

impl Drop for PlaceboContext {
    fn drop(&mut self) {
        // Порядок: renderer -> opengl -> log. `pl_tex`-объекты уничтожаются
        // до этого — см. порядок полей `Renderer` и `ImagePass::destroy`.
        // SAFETY: единственный владелец всех трёх хэндлов.
        unsafe {
            placebo::pl_renderer_destroy(&mut self.renderer);
            placebo::pl_opengl_destroy(&mut self.gl);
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
