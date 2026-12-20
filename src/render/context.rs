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
    cache: placebo::pl_cache,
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
    pub fn new(
        get_proc_address: &dyn Fn(&CStr) -> *const c_void,
        dither: Option<Vec<u8>>,
    ) -> anyhow::Result<Self> {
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
            cache: core::ptr::null(),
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
        if let Some(bytes) = dither.filter(|data| !data.is_empty()) {
            ctx.cache = new_cache();
            // SAFETY: only this process's libplacebo serialization is accepted.
            // The context keeps the cache alive until after GL teardown.
            unsafe {
                if placebo::pl_cache_load(ctx.cache, bytes.as_ptr(), bytes.len()) > 0 {
                    placebo::pl_gpu_set_cache(gpu, ctx.cache);
                    crate::prof::mark_once("video: dither cache attached");
                }
            }
        }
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
            if !self.cache.is_null() {
                placebo::pl_cache_destroy(&mut self.cache);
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

// The standard blue-noise LUT is CPU-generated and independent of the GL
// context. Use libplacebo's own cache key and generator. A different preset
// or a slow worker simply misses and lets the renderer generate its own LUT.
const CACHE_LIMIT: usize = 64 * 1024;

fn new_cache() -> placebo::pl_cache {
    // SAFETY: all callbacks and the optional log default to NULL.
    unsafe {
        let params = placebo::pl_cache_params {
            max_total_size: CACHE_LIMIT,
            max_object_size: CACHE_LIMIT,
            ..core::mem::zeroed()
        };
        placebo::pl_cache_create(&params)
    }
}

/// CPU-only dummy backend. No GL entry points or shared native objects.
fn prepare_dither() -> Vec<u8> {
    use core::ptr::{null, null_mut};
    let mut bytes = vec![0; CACHE_LIMIT];
    let mut cache = new_cache();
    // SAFETY: the dummy backend accepts NULL defaults. The shader object
    // starts at NULL and is destroyed while its owning dummy GPU is live.
    // Only the serialized, bounded cache leaves this worker.
    unsafe {
        let mut gpu = placebo::pl_gpu_dummy_create(null(), null());
        if !gpu.is_null() {
            placebo::pl_gpu_set_cache(gpu, cache);
            let params = placebo::pl_shader_params {
                gpu,
                ..core::mem::zeroed()
            };
            let mut shader = placebo::pl_shader_alloc(null(), &params);
            if !shader.is_null() {
                let mut state = null_mut();
                placebo::pl_shader_dither(shader, 8, &mut state, null());
                placebo::pl_shader_free(&mut shader);
                placebo::pl_shader_obj_destroy(&mut state);
            }
            placebo::pl_gpu_dummy_destroy(&mut gpu);
        }
        let size = placebo::pl_cache_save(cache, bytes.as_mut_ptr(), bytes.len());
        placebo::pl_cache_destroy(&mut cache);
        bytes.truncate(if size <= CACHE_LIMIT { size } else { 0 });
    }
    bytes
}

pub fn start_dither() -> Option<std::sync::mpsc::Receiver<Vec<u8>>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("video-dither".into())
        .spawn(move || {
            crate::prof::mark_once("video: begin dither preparation");
            let _ = tx.send(prepare_dither());
            crate::prof::mark_once("video: end dither preparation");
        })
        .ok()?;
    Some(rx)
}

#[cfg(test)]
#[test]
fn dither_cache_round_trip() {
    let bytes = prepare_dither();
    assert!(bytes.len() <= CACHE_LIMIT);
    let mut cache = new_cache();
    // SAFETY: byte slice is a serialization by the same libplacebo.
    let loaded = unsafe {
        let count = placebo::pl_cache_load(cache, bytes.as_ptr(), bytes.len());
        placebo::pl_cache_destroy(&mut cache);
        count
    };
    assert!(loaded > 0);
}
