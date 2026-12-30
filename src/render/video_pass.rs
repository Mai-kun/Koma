//! Видео-пасс: декодированные `AVFrame` из очереди [`FrameMsg`] загружаются
//! в `libplacebo` и рендерятся под UI (underlay).
//!
//! Системный libplacebo собран БЕЗ libav-поддержки (нет `pl_map_avframe`),
//! поэтому `AVFrame` -> `pl_frame` маппится вручную: планы загружаются через
//! `pl_upload_plane` (раскладка пиксельного формата — [`layout_for`]),
//! колорметрия и HDR-метаданные (MasteringDisplay/ContentLight side data)
//! переносятся из полей `AVFrame` в `pl_color_repr`/`pl_color_space`.
//! Рендер — `pl_render_image` с дефолтными параметрами (`pl_render_default_params`
//! через `extern static`): YUV->RGB, HDR tone mapping в SDR, дебандинг и
//! дизеринг включены дефолтами libplacebo.
//!
//! Синхронизация A/V (audio-master): в `BeforeRendering` голова очереди
//! сравнивается с `AudioClock::position_us()`; ранний кадр ждёт на экране в
//! текущем состоянии, опоздавшие кадры (> [`LATE_DROP_US`] при наличии
//! следующего) отбрасываются. Без аудиопотока в файле часы ведёт сам пасс
//! (системные `Instant`-часы). На паузе новых перерисовок не запрашивается,
//! текущий кадр остаётся отрисованным.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::num::NonZeroU32;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};
use ffmpeg_sys_next as av;
use glow::HasContext;

use super::context::{CLEAR_COLOR, PlaceboContext};
use super::gl_state::GlStateGuard;
use super::placebo;
use crate::audio::clock::AudioClock;
use crate::media::ffmpeg_lazy::ffi;
use crate::media::subtitles::{SubBitmap, SubtitleEngine};
use crate::media::video_dec::{ExternalSub, FrameMsg, SubEvent, VideoFrame, VideoInfo};
use crate::render::image_edit::ColorAdjustment;
use crate::settings::{self, Quality, SubMode};
use crate::video_tools::{
    AspectMode, CropRect, FrameRect, VideoEdits, VideoView, ViewportGeometry, combined_quarters,
    dest_rect_edits, wall_delay_us,
};

/// `GL_RGBA8` — внутренний формат target-обёртки (см. `pl_opengl_wrap_params`).
const GL_RGBA8: c_int = 0x8058;

/// Допуск раннего показа: кадр с PTS до clock+SLACK считается «на время».
const EARLY_SLACK_US: u64 = 1_000;
/// Опоздание, при котором кадр отбрасывается при наличии следующего.
const LATE_DROP_US: u64 = 20_000;

pub const VIDEO_TICK: Duration = Duration::from_millis(8);

/// Leave the normal and paused polling paths alone. Faster media has too
/// little scheduling headroom at 8 ms (120 fps has 8.33 ms per frame).
/// Only poll sooner; redraw eligibility still follows the media clock.
pub fn video_poll_interval(fps: f64, speed: f32, playing: bool) -> Duration {
    let effective_fps = fps * f64::from(speed);
    if playing && effective_fps.is_finite() && effective_fps > 75.0 {
        Duration::from_millis(4)
    } else {
        VIDEO_TICK
    }
}

/// Interpolate within audio already submitted. CPAL advances the master in
/// whole buffers, which otherwise beats against the frame and timer periods.
/// A stopped master is a hard ceiling, including on an underrun.
struct AudioDeadline {
    generation: u64,
    speed: f32,
    at: Instant,
    position: u64,
    submitted: u64,
}

impl AudioDeadline {
    fn sample(last: &mut Option<Self>, clock: &AudioClock, now: Instant) -> u64 {
        let generation = clock.generation();
        let speed = clock.speed();
        let submitted = clock.position_us();
        let mut position = submitted;
        if let Some(prev) = last
            && prev.generation == generation
            && prev.speed == speed
            && prev.position <= submitted
        {
            let media_us = |dt: Duration| (dt.as_secs_f64() * 1e6 * f64::from(speed)) as u64;
            // Reserve at least the last observed master step. At 2x, a
            // single 10 ms output block consumes the entire lateness budget.
            let step = submitted.saturating_sub(prev.submitted);
            let lag = LATE_DROP_US.saturating_sub(media_us(VIDEO_TICK).max(step));
            let elapsed = media_us(now.saturating_duration_since(prev.at));
            position = prev
                .position
                .saturating_add(elapsed)
                .clamp(submitted.saturating_sub(lag), submitted);
        }
        *last = Some(Self {
            generation,
            speed,
            at: now,
            position,
            submitted,
        });
        position
    }
}

/// Keep the oldest due frame inside the sync budget. A single audio
/// callback can make two frames due at once. Never discard the only due
/// frame, even after a stall or across a long VFR interval.
fn due_index(pts: impl Iterator<Item = u64>, clock_us: u64) -> Option<usize> {
    let mut due = None;
    for (index, pts_us) in pts.enumerate() {
        if pts_us > clock_us.saturating_add(EARLY_SLACK_US) {
            break;
        }
        due = Some(index);
        if clock_us.saturating_sub(pts_us) <= LATE_DROP_US {
            break;
        }
    }
    due
}

/// Опоздание головы очереди, при котором пауза рендера считается сбоем
/// (больше порога вмешиваются штатные паузы VFR-видео: голова ждёт своего
/// PTS, часы идут — опоздание исчисляется миллисекундами).
const LATE_WARN_US: u64 = 50_000;
/// Отрисовка дольше этого порога — BeforeRendering съедает кадровые
/// интервалы (тот же порог, что у лога «отрисовка затянулась»).
const SLOW_RENDER_MS: u64 = 25;
/// Период лога пропущенных кадров (сумма) — чтобы не заваливать журнал.
const DROP_LOG_EVERY: u64 = 30;
/// Лимит буфера показа на UI-стороне (страховка от потока кадров).
const REORDER_CAP: usize = 12;
/// Запас показа по времени: pull не выгребает из канала кадры дальше этого
/// запаса от часов. Декодер (в разы быстрее реального времени) иначе
/// переполнял буфер, а вытеснение убирало САМЫЙ РАННИЙ (ближайший к показу)
/// кадр — голова становилась «будущей», и видео замирало, пока часы
/// догоняли убежавшую очередь, затем шёл рывок на несколько секунд.
const LOOKAHEAD_US: u64 = 250_000;
/// Максимальная сторона атласа субтитров (R8, байт/пиксель: 16 МБ).
const ATLAS_MAX: i32 = 4096;
/// Гейт старта: часы не пускаются до готовности первого кадра, но неисправный
/// поток не должен морозить воспроизведение навсегда — страховочный таймаут.
const GATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Период телеметрии рендера (каждый N-й отрисованный кадр).
const RENDER_LOG_EVERY: u64 = 120;
/// Интервал опроса кадров шага (redraw_delay при активном шаге).
const STEP_POLL: u64 = 8_000;

// C-глобалы libplacebo (пресеты рендера). В биндинги bindgen не попали
// (allowlist `PL_.*` — верхний регистр), объявляем вручную; символы проверены
// в libplacebo.so (nm: pl_render_default_params/pl_render_fast_params/
// pl_render_high_quality_params).
// MSVC must access DLL data via the import address table.
#[cfg_attr(placebo_dll, link(name = "placebo", kind = "dylib"))]
unsafe extern "C" {
    static pl_render_default_params: placebo::pl_render_params;
    static pl_render_fast_params: placebo::pl_render_params;
    static pl_render_high_quality_params: placebo::pl_render_params;
}

// ---------------------------------------------------------------------------
// Цветокоррекция видео: uniform-проходы (по образцу проверенного gfx.rs)
// ---------------------------------------------------------------------------

/// RGBA8-таргет (GL-текстура + FBO) для пайплайна цветокоррекции.
struct ColorRt {
    tex: NonZeroU32,
    fbo: NonZeroU32,
    w: i32,
    h: i32,
}

/// GL-инфраструктура цветокоррекции видео. Три программы (pre-пасс резкости
/// Unsharp Mask 3×3, точечная цветокоррекция, копия на экран) компилируются
/// ОДИН РАЗ; параметры драга идут через `glUniform` — никакой перекомпиляции
/// шейдеров (требование NVIDIA-безопасности из gfx.rs: ветвления и
/// texelFetch в шейдере отсутствуют, резкость — отдельным минимальным
/// пассом). Применяется СТРОГО к видеокадру: субтитры libass рисуются
/// отдельным вызовом `pl_render_image` ПОСЛЕ цвет-пасса
/// (`skip_target_clearing`), UI — FemtoVG поверх всего.
struct VideoColorGfx {
    is_es: bool,
    vao: Option<glow::NativeVertexArray>,
    vbo: Option<glow::NativeBuffer>,
    sharpen: Option<glow::NativeProgram>,
    u_sharp_size: Option<glow::NativeUniformLocation>,
    u_sharp_amt: Option<glow::NativeUniformLocation>,
    color: Option<glow::NativeProgram>,
    u_color: [Option<glow::NativeUniformLocation>; COLOR_UNIS],
    copy: Option<glow::NativeProgram>,
    rt_a: Option<ColorRt>,
    rt_b: Option<ColorRt>,
}

/// Cached once on first use. The sampler uses texture unit zero.
const COLOR_UNIS: usize = 12;
const COLOR_UNI_NAMES: [&str; COLOR_UNIS] = [
    "u_dest",
    "u_exposure",
    "u_brightness",
    "u_contrast",
    "u_saturation",
    "u_gamma",
    "u_temperature",
    "u_tint",
    "u_shadows",
    "u_highlights",
    "u_vignette",
    "u_filter",
];

/// Вершинный шейдер фуллскрин-квада (как в gfx.rs).
const VS_QUAD: &str = r#"
in vec2 a_pos;
out vec2 v_uv;
void main() {
    v_uv = a_pos * 0.5 + 0.5;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;

/// Копия в таргет (перенос кадра на экран; сэмплер — TEXTURE0).
const FS_COPY: &str = r#"
uniform sampler2D u_tex;
in vec2 v_uv;
out vec4 o_color;
void main() { o_color = texture(u_tex, v_uv); }
"#;

/// Pre-пасс резкости (Unsharp Mask 3×3) — дословно проверенный FS_SHARPEN
/// из gfx.rs (отдельный минимальный шейдер: девять выборок в одном шейдере
/// с цветокоррекцией провоцировали ошибку компиляции NVIDIA).
const FS_SHARPEN: &str = r#"
uniform sampler2D u_tex;
uniform vec2 u_size;
uniform float u_sharpen;
in vec2 v_uv;
out vec4 o_color;

void main() {
    vec2 t = 1.0 / u_size;
    vec4 s = texture(u_tex, v_uv);
    vec3 c = s.rgb;
    vec3 n0 = texture(u_tex, v_uv + vec2(-t.x, -t.y)).rgb;
    vec3 n1 = texture(u_tex, v_uv + vec2( 0.0, -t.y)).rgb;
    vec3 n2 = texture(u_tex, v_uv + vec2( t.x, -t.y)).rgb;
    vec3 n3 = texture(u_tex, v_uv + vec2(-t.x,  0.0)).rgb;
    vec3 n4 = texture(u_tex, v_uv + vec2( t.x,  0.0)).rgb;
    vec3 n5 = texture(u_tex, v_uv + vec2(-t.x,  t.y)).rgb;
    vec3 n6 = texture(u_tex, v_uv + vec2( 0.0,  t.y)).rgb;
    vec3 n7 = texture(u_tex, v_uv + vec2( t.x,  t.y)).rgb;
    vec3 blur = (c + n0 + n1 + n2 + n3 + n4 + n5 + n6 + n7) / 9.0;
    c = clamp(c + u_sharpen * (c - blur), 0.0, 1.0);
    o_color = vec4(c, s.a);
}
"#;

/// Use the image editor's point operations on the SDR render target,
/// after the optional sharpener and before subtitle composition.
const FS_VCOLOR: &str = r#"
uniform sampler2D u_tex;
uniform float u_exposure;
uniform float u_brightness;
uniform float u_contrast;
uniform float u_saturation;
uniform float u_gamma;
uniform float u_temperature;
uniform float u_tint;
uniform float u_shadows;
uniform float u_highlights;
uniform float u_vignette;
uniform float u_filter;
uniform vec4 u_dest; // center and half-size in framebuffer coordinates
in vec2 v_uv;
out vec4 o_color;

const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

void main() {
    vec2 offset = gl_FragCoord.xy - u_dest.xy;
    // The destination may be smaller than the previous frame. Reusing the
    // target must not expose pixels from the previous crop in the bars.
    if (any(greaterThan(abs(offset), u_dest.zw))) {
        o_color = vec4(0.0, 0.0, 0.0, 1.0);
        return;
    }
    vec4 s = texture(u_tex, v_uv);
    vec3 c = s.rgb;
    c *= exp2(u_exposure);
    c = u_contrast * c + u_brightness;
    float luma = dot(c, LUMA);
    c = mix(vec3(luma), c, u_saturation);
    float dark = max(1.0 - luma, 0.0);
    float bright = max(luma, 0.0);
    c *= 1.0 + 0.75 * u_shadows * dark * dark;
    c *= 1.0 + 0.75 * u_highlights * bright * bright;
    c.r *= 1.0 + 0.25 * u_temperature;
    c.b *= 1.0 - 0.25 * u_temperature;
    c.g *= 1.0 - 0.25 * u_tint;
    if (u_gamma != 1.0)
        c = pow(max(c, vec3(0.0)), vec3(1.0 / u_gamma));
    vec3 sepia = vec3(
        dot(c, vec3(0.393, 0.769, 0.189)),
        dot(c, vec3(0.349, 0.686, 0.168)),
        dot(c, vec3(0.272, 0.534, 0.131)));
    c = mix(c, sepia, u_filter);
    c *= 1.0 + u_vignette * dot(offset, offset) / max(dot(u_dest.zw, u_dest.zw), 1e-6);
    o_color = vec4(clamp(c, 0.0, 1.0), s.a);
}
"#;

impl VideoColorGfx {
    /// Создать программы и таргеты (идемпотентно; пересоздание — при смене
    /// размеров окна).
    fn ensure(&mut self, gl: &glow::Context, w: i32, h: i32) -> anyhow::Result<()> {
        if w <= 0 || h <= 0 {
            anyhow::bail!("цвет-пасс видео: нулевой viewport {w}x{h}");
        }
        // SAFETY: контекст current (BeforeRendering); все объекты — наши.
        unsafe {
            if self.vbo.is_none() {
                let version = gl.get_parameter_string(glow::VERSION);
                self.is_es = version.contains("ES");
                let vao = gl
                    .create_vertex_array()
                    .map_err(|e| anyhow::anyhow!("vao цвет-пасса: {e}"))?;
                self.vao = Some(vao);
                let vbo = gl
                    .create_buffer()
                    .map_err(|e| anyhow::anyhow!("vbo цвет-пасса: {e}"))?;
                self.vbo = Some(vbo);
                gl.bind_vertex_array(Some(vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                let verts: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
                gl.buffer_data_u8_slice(
                    glow::ARRAY_BUFFER,
                    core::slice::from_raw_parts(verts.as_ptr().cast(), 32),
                    glow::STATIC_DRAW,
                );
                gl.enable_vertex_attrib_array(0);
                gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
                gl.bind_vertex_array(None);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                let sharpen = Self::compile(gl, self.is_es, VS_QUAD, FS_SHARPEN)?;
                self.sharpen = Some(sharpen);
                let color = Self::compile(gl, self.is_es, VS_QUAD, FS_VCOLOR)?;
                self.color = Some(color);
                let copy = Self::compile(gl, self.is_es, VS_QUAD, FS_COPY)?;
                self.copy = Some(copy);
                self.u_sharp_size = gl.get_uniform_location(sharpen, "u_size");
                self.u_sharp_amt = gl.get_uniform_location(sharpen, "u_sharpen");
                self.u_color = COLOR_UNI_NAMES
                    .iter()
                    .map(|n| gl.get_uniform_location(color, n))
                    .collect::<Vec<_>>()
                    .try_into()
                    .expect("число uniform'ов цвет-пасса");
            }
            let recreate = self.rt_a.as_ref().is_none_or(|rt| rt.w != w || rt.h != h);
            if recreate || self.rt_b.is_none() {
                if let Some(mut rt) = self.rt_a.take() {
                    Self::drop_rt(gl, &mut rt);
                }
                if let Some(mut rt) = self.rt_b.take() {
                    Self::drop_rt(gl, &mut rt);
                }
                self.rt_a = Some(Self::create_rt(gl, w, h)?);
                self.rt_b = Some(Self::create_rt(gl, w, h)?);
            }
        }
        Ok(())
    }

    /// Компиляция программы (как в gfx.rs; a_pos — location 0).
    ///
    /// SAFETY: контекст current.
    unsafe fn compile(
        gl: &glow::Context,
        is_es: bool,
        vs: &str,
        fs: &str,
    ) -> anyhow::Result<glow::NativeProgram> {
        let version = if is_es {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 330 core\n"
        };
        let (vs, fs) = (format!("{version}{vs}"), format!("{version}{fs}"));
        let shader = |kind: u32, src: &str| -> anyhow::Result<glow::NativeShader> {
            // SAFETY: контекст current; новый шейдер.
            let sh = unsafe { gl.create_shader(kind) }
                .map_err(|e| anyhow::anyhow!("create_shader: {e}"))?;
            unsafe {
                gl.shader_source(sh, src);
                gl.compile_shader(sh);
                if !gl.get_shader_compile_status(sh) {
                    let log = gl.get_shader_info_log(sh);
                    gl.delete_shader(sh);
                    anyhow::bail!("шейдер не скомпилился: {log}");
                }
            }
            Ok(sh)
        };
        // SAFETY: только что созданные шейдеры; программа новая.
        unsafe {
            let vsh = shader(glow::VERTEX_SHADER, &vs)?;
            let fsh = shader(glow::FRAGMENT_SHADER, &fs).inspect_err(|_| gl.delete_shader(vsh))?;
            let program = gl
                .create_program()
                .inspect_err(|_| {
                    gl.delete_shader(vsh);
                    gl.delete_shader(fsh);
                })
                .map_err(|e| anyhow::anyhow!("create_program: {e}"))?;
            gl.attach_shader(program, vsh);
            gl.attach_shader(program, fsh);
            gl.bind_attrib_location(program, 0, "a_pos");
            gl.link_program(program);
            gl.delete_shader(vsh);
            gl.delete_shader(fsh);
            if !gl.get_program_link_status(program) {
                let log = gl.get_program_info_log(program);
                gl.delete_program(program);
                anyhow::bail!("линковка: {log}");
            }
            Ok(program)
        }
    }

    /// RGBA8-таргет (LINEAR/CLAMP) — упрощённый аналог gfx::create_rt.
    ///
    /// SAFETY: контекст current.
    unsafe fn create_rt(gl: &glow::Context, w: i32, h: i32) -> anyhow::Result<ColorRt> {
        unsafe {
            let tex = gl
                .create_texture()
                .map_err(|e| anyhow::anyhow!("tex цвет-пасса: {e}"))?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w,
                h,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
            let fbo = gl
                .create_framebuffer()
                .inspect_err(|_| gl.delete_texture(tex))
                .map_err(|e| anyhow::anyhow!("FBO цвет-пасса: {e}"))?;
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            if status != glow::FRAMEBUFFER_COMPLETE {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(tex);
                anyhow::bail!("FBO неполон (0x{status:x})");
            }
            Ok(ColorRt {
                tex: tex.0,
                fbo: fbo.0,
                w,
                h,
            })
        }
    }

    /// Освобождение таргета.
    ///
    /// SAFETY: контекст current.
    unsafe fn drop_rt(gl: &glow::Context, rt: &mut ColorRt) {
        unsafe {
            gl.delete_framebuffer(glow::NativeFramebuffer(rt.fbo));
            gl.delete_texture(glow::NativeTexture(rt.tex));
        }
    }

    /// Полное освобождение (teardown).
    ///
    /// SAFETY: контекст current.
    unsafe fn destroy(&mut self, gl: &glow::Context) {
        unsafe {
            if let Some(mut rt) = self.rt_a.take() {
                Self::drop_rt(gl, &mut rt);
            }
            if let Some(mut rt) = self.rt_b.take() {
                Self::drop_rt(gl, &mut rt);
            }
            if let Some(p) = self.sharpen.take() {
                gl.delete_program(p);
            }
            if let Some(p) = self.color.take() {
                gl.delete_program(p);
            }
            if let Some(p) = self.copy.take() {
                gl.delete_program(p);
            }
            if let Some(b) = self.vbo.take() {
                gl.delete_buffer(b);
            }
            if let Some(v) = self.vao.take() {
                gl.delete_vertex_array(v);
            }
        }
    }

    /// Нарисовать квад активной программой.
    ///
    /// SAFETY: контекст current; программа/VAO привязаны вызывающим.
    unsafe fn draw_quad(&self, gl: &glow::Context) {
        unsafe {
            if let Some(vao) = self.vao {
                gl.bind_vertex_array(Some(vao));
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
        }
    }
}

impl Default for VideoColorGfx {
    fn default() -> Self {
        Self {
            is_es: false,
            vao: None,
            vbo: None,
            sharpen: None,
            u_sharp_size: None,
            u_sharp_amt: None,
            color: None,
            u_color: [None; COLOR_UNIS],
            copy: None,
            rt_a: None,
            rt_b: None,
        }
    }
}

// Before the delayed timeline begins no cue is active, including cues at zero.
fn subtitle_time(clock_us: u64, delay_ms: i32) -> Option<u64> {
    clock_us.checked_add_signed(-i64::from(delay_ms) * 1000)
}

#[test]
fn signed_subtitle_delay_tracks_media_clock_and_hides_zero_cues() {
    use crate::media::subtitles::{build_ass_from_events, parse_srt};
    let mut engine = SubtitleEngine::new(&[]).expect("init");
    engine.set_mode(SubMode::PlainText);
    let srt = "1
00:00:00,000 --> 00:00:01,000
First
";
    engine.set_external_file(build_ass_from_events(&parse_srt(srt)).into_bytes());
    let mut cue = |now, delay| subtitle_time(now, delay).and_then(|t| engine.plain_text(t));
    assert_eq!(cue(249_999, 250), None);
    assert_eq!(cue(250_000, 250).as_deref(), Some("First"));
    assert_eq!(cue(749_999, -250).as_deref(), Some("First"));
    assert_eq!(cue(750_000, -250), None);
    assert_eq!(cue(750_000, 0).as_deref(), Some("First"));
}

/// Источник кадров (хэндлы видеосессии, перенаправленные из main.rs).
pub struct VideoSource {
    pub subtitle_delay_ms: Arc<AtomicI32>,
    pub frame_rx: Receiver<FrameMsg>,
    pub serial: Arc<AtomicU64>,
    pub clock: Arc<AudioClock>,
    /// Есть ли аудиопоток (иначе часы ведёт VideoPass через `Instant`).
    pub has_audio_stream: bool,
    pub info: VideoInfo,
    /// Флаг конца видео (из сессии).
    pub ended: Arc<AtomicU64>,
    /// Путь файла (для логов).
    pub path: PathBuf,
}

/// Загруженный кадр (текстуры планов живут в кэше [`VideoPass::tex_cache`]).
struct Current {
    frame: VideoFrame,
    planes: [placebo::pl_plane; 4],
    num_planes: c_int,
    bits: placebo::pl_bit_encoding,
}

/// Контейнер оверлеев субтитров текущего кадра: атлас-текстура R8 + части.
/// Все векторы держат память, на которую ссылаются `pl_overlay` при вызове
/// `pl_render_image`.
struct SubOverlays {
    /// R8-атлас (упакованные альфа-битмапы libass).
    atlas: placebo::pl_tex,
    /// Размер атласа (пересоздание только при смене).
    atlas_w: i32,
    atlas_h: i32,
    /// Части (source-прямоугольники в атласе + позиции в кадре).
    parts: Vec<placebo::pl_overlay_part>,
    /// Оверлеи (по одному на битмап libass).
    overlays: Vec<placebo::pl_overlay>,
}

/// Состояние субтитрового слоя.
struct Subtitles {
    engine: SubtitleEngine,
    /// Канал декодированных событий (демультиплексор -> рендер).
    events: Receiver<SubEvent>,
    /// Загруженные оверлеи текущего кадра.
    overlays: Option<SubOverlays>,
    /// CPU-буфер атласа (переиспользуется между кадрами).
    atlas_buf: Vec<u8>,
    /// Чистый текст текущего кадра (PlainText, для Slint UI).
    plain_text: Option<String>,
}

/// Only byte-aligned, uniform-depth formats from pixfmt_from_int are accepted.
#[derive(Clone, Default)]
struct PlaneSpec {
    w_shift: u8,
    h_shift: u8,
    pixel_stride: usize,
    components: usize,
    map: [c_int; 4],
    sizes: [c_int; 4],
}

impl PlaneSpec {
    fn dimensions(&self, width: u32, height: u32) -> (u32, u32) {
        (
            width.div_ceil(1 << self.w_shift),
            height.div_ceil(1 << self.h_shift),
        )
    }
}

struct Layout {
    planes: Vec<PlaneSpec>,
    bits: placebo::pl_bit_encoding,
}

fn layout_for(pixfmt: av::AVPixelFormat) -> Option<Layout> {
    pixfmt_from_int(pixfmt as i32)?;
    crate::media::ffmpeg_lazy::FfmpegRuntime::get().ok()?;
    // SAFETY: libavutil returns an immutable static descriptor or null.
    let desc = unsafe { av::av_pix_fmt_desc_get(pixfmt).as_ref()? };
    let first = &desc.comp[0];
    let bytes = (first.depth + first.shift + 7) / 8;
    let bits = placebo::pl_bit_encoding {
        sample_depth: bytes * 8,
        color_depth: first.depth,
        bit_shift: first.shift,
    };
    let mut planes = Vec::with_capacity(3);
    for (channel, c) in desc.comp[..desc.nb_components as usize].iter().enumerate() {
        let p = usize::try_from(c.plane).ok()?;
        if p >= 4 || c.depth != first.depth || c.shift != first.shift || c.offset % bytes != 0 {
            return None;
        }
        // GBRP lists R first, even though its plane number is 2.
        if p >= planes.len() {
            planes.resize(p + 1, PlaneSpec::default());
        }
        let plane = &mut planes[p];
        if channel == 1 || channel == 2 {
            plane.w_shift = desc.log2_chroma_w;
            plane.h_shift = desc.log2_chroma_h;
        }
        let slot = usize::try_from(c.offset / bytes).ok()?;
        *plane.map.get_mut(slot)? = channel as c_int;
        plane.sizes[slot] = bits.sample_depth;
        plane.components += 1;
        plane.pixel_stride = usize::try_from(c.step).ok()?;
    }
    Some(Layout { planes, bits })
}

/// Безопасная конверсия `AVFrame.format` (c_int) в пиксельный формат:
/// перебор поддержанных значений (без transmute произвольных чисел).
pub(crate) fn pixfmt_from_int(v: i32) -> Option<av::AVPixelFormat> {
    use av::AVPixelFormat as P;
    [
        P::AV_PIX_FMT_YUV420P,
        P::AV_PIX_FMT_YUVJ420P,
        P::AV_PIX_FMT_YUV422P,
        P::AV_PIX_FMT_YUVJ422P,
        P::AV_PIX_FMT_YUV444P,
        P::AV_PIX_FMT_YUVJ444P,
        P::AV_PIX_FMT_NV12,
        P::AV_PIX_FMT_NV21,
        P::AV_PIX_FMT_YUV420P10LE,
        P::AV_PIX_FMT_YUV422P10LE,
        P::AV_PIX_FMT_YUV444P10LE,
        P::AV_PIX_FMT_YUV420P16LE,
        P::AV_PIX_FMT_YUV422P16LE,
        P::AV_PIX_FMT_YUV444P16LE,
        P::AV_PIX_FMT_P010LE,
        P::AV_PIX_FMT_P016LE,
        P::AV_PIX_FMT_GBRP,
        P::AV_PIX_FMT_GBRP10LE,
        P::AV_PIX_FMT_GBRP16LE,
        P::AV_PIX_FMT_RGB24,
        P::AV_PIX_FMT_BGR24,
        P::AV_PIX_FMT_GRAY8,
        P::AV_PIX_FMT_GRAY16LE,
    ]
    .into_iter()
    .find(|p| *p as i32 == v)
}

/// Zero-инициализация POD-структур bindgen; обязательные поля заполняются явно.
unsafe fn zeroed<T>() -> T {
    // SAFETY: POD-структуры C ABI из биндингов libplacebo.
    unsafe { core::mem::zeroed() }
}

/// Matrix selection shared with the CPU snapshot path. Match libplacebo's
/// resolution heuristic when a YUV frame is untagged or incorrectly tagged RGB.
pub(crate) fn source_matrix(f: &av::AVFrame, fmt: av::AVPixelFormat) -> av::AVColorSpace {
    use av::{AVColorSpace as S, AVPixelFormat as P};
    match fmt {
        P::AV_PIX_FMT_RGB24
        | P::AV_PIX_FMT_BGR24
        | P::AV_PIX_FMT_GBRP
        | P::AV_PIX_FMT_GBRP10LE
        | P::AV_PIX_FMT_GBRP16LE => S::AVCOL_SPC_RGB,
        _ => match f.colorspace {
            S::AVCOL_SPC_BT709
            | S::AVCOL_SPC_BT470BG
            | S::AVCOL_SPC_SMPTE170M
            | S::AVCOL_SPC_SMPTE240M
            | S::AVCOL_SPC_BT2020_NCL
            | S::AVCOL_SPC_BT2020_CL => f.colorspace,
            _ if f.width >= 1280 || f.height > 576 => S::AVCOL_SPC_BT709,
            _ => S::AVCOL_SPC_BT470BG,
        },
    }
}

pub(crate) fn full_range(f: &av::AVFrame, fmt: av::AVPixelFormat) -> bool {
    use av::{AVColorRange as R, AVPixelFormat as P};
    match f.color_range {
        R::AVCOL_RANGE_JPEG => true,
        R::AVCOL_RANGE_MPEG => false,
        _ => {
            matches!(
                fmt,
                P::AV_PIX_FMT_YUVJ420P
                    | P::AV_PIX_FMT_YUVJ422P
                    | P::AV_PIX_FMT_YUVJ444P
                    | P::AV_PIX_FMT_GRAY8
                    | P::AV_PIX_FMT_GRAY16LE
            ) || source_matrix(f, fmt) == av::AVColorSpace::AVCOL_SPC_RGB
        }
    }
}

fn color_system(spc: av::AVColorSpace) -> placebo::pl_color_system {
    use av::AVColorSpace as S;
    match spc {
        S::AVCOL_SPC_BT709 => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_709,
        S::AVCOL_SPC_SMPTE240M => placebo::pl_color_system_PL_COLOR_SYSTEM_SMPTE_240M,
        S::AVCOL_SPC_BT2020_NCL => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_2020_NC,
        S::AVCOL_SPC_BT2020_CL => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_2020_C,
        S::AVCOL_SPC_RGB => placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
        _ => placebo::pl_color_system_PL_COLOR_SYSTEM_BT_601,
    }
}

fn chroma_offset(loc: av::AVChromaLocation) -> (f32, f32) {
    use av::AVChromaLocation as L;
    let loc = match loc {
        L::AVCHROMA_LOC_CENTER => placebo::pl_chroma_location_PL_CHROMA_CENTER,
        L::AVCHROMA_LOC_TOPLEFT => placebo::pl_chroma_location_PL_CHROMA_TOP_LEFT,
        L::AVCHROMA_LOC_TOP => placebo::pl_chroma_location_PL_CHROMA_TOP_CENTER,
        L::AVCHROMA_LOC_BOTTOMLEFT => placebo::pl_chroma_location_PL_CHROMA_BOTTOM_LEFT,
        L::AVCHROMA_LOC_BOTTOM => placebo::pl_chroma_location_PL_CHROMA_BOTTOM_CENTER,
        _ => placebo::pl_chroma_location_PL_CHROMA_LEFT,
    };
    let (mut x, mut y) = (0.0, 0.0);
    // SAFETY: both outputs are live for this synchronous libplacebo call.
    unsafe { placebo::pl_chroma_location_offset(loc, &mut x, &mut y) };
    (x, y)
}

/// AVFrame -> pl_color_primaries (конверсия AVCOL_PRI).
fn color_primaries(pri: av::AVColorPrimaries) -> placebo::pl_color_primaries {
    use av::AVColorPrimaries as P;
    match pri {
        P::AVCOL_PRI_BT709 => placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
        P::AVCOL_PRI_BT470BG => placebo::pl_color_primaries_PL_COLOR_PRIM_BT_601_625,
        P::AVCOL_PRI_SMPTE170M | P::AVCOL_PRI_SMPTE240M => {
            placebo::pl_color_primaries_PL_COLOR_PRIM_BT_601_525
        }
        P::AVCOL_PRI_BT2020 => placebo::pl_color_primaries_PL_COLOR_PRIM_BT_2020,
        P::AVCOL_PRI_SMPTE431 => placebo::pl_color_primaries_PL_COLOR_PRIM_DCI_P3,
        P::AVCOL_PRI_SMPTE432 => placebo::pl_color_primaries_PL_COLOR_PRIM_DISPLAY_P3,
        _ => placebo::pl_color_primaries_PL_COLOR_PRIM_UNKNOWN,
    }
}

/// AVFrame -> pl_color_transfer (конверсия AVCOL_TRC). Неизвестный transfer
/// для SDR-видео — BT.1886 (дисплейная гамма, стандартная практика).
fn color_transfer(trc: av::AVColorTransferCharacteristic) -> placebo::pl_color_transfer {
    use av::AVColorTransferCharacteristic as T;
    match trc {
        T::AVCOL_TRC_SMPTE2084 => placebo::pl_color_transfer_PL_COLOR_TRC_PQ,
        T::AVCOL_TRC_ARIB_STD_B67 => placebo::pl_color_transfer_PL_COLOR_TRC_HLG,
        T::AVCOL_TRC_IEC61966_2_1 => placebo::pl_color_transfer_PL_COLOR_TRC_SRGB,
        T::AVCOL_TRC_LINEAR => placebo::pl_color_transfer_PL_COLOR_TRC_LINEAR,
        T::AVCOL_TRC_GAMMA22 => placebo::pl_color_transfer_PL_COLOR_TRC_GAMMA22,
        T::AVCOL_TRC_GAMMA28 => placebo::pl_color_transfer_PL_COLOR_TRC_GAMMA28,
        _ => placebo::pl_color_transfer_PL_COLOR_TRC_BT_1886,
    }
}

/// FFmpeg-структуры HDR-метаданных не попадают в биндинги ffmpeg-sys-next —
/// объявляем локально по системным заголовкам (`libavutil/
/// mastering_display_metadata.h`): читаем проверенный префикс, размер структуры не входит в ABI.
#[repr(C)]
struct AvMasteringDisplayMetadata {
    display_primaries: [[av::AVRational; 2]; 3],
    white_point: [av::AVRational; 2],
    min_luminance: av::AVRational,
    max_luminance: av::AVRational,
    has_primaries: c_int,
    has_luminance: c_int,
}

#[repr(C)]
struct AvContentLightMetadata {
    max_cll: c_uint,
    max_fall: c_uint,
}

/// Перенос HDR-метаданных из side data кадра в `pl_hdr_metadata`.
unsafe fn map_hdr_metadata(frame: *const av::AVFrame, hdr: &mut placebo::pl_hdr_metadata) {
    // SAFETY: frame — валидный декодированный кадр; side data читается
    // только на время вызова.
    unsafe {
        let mdm = av::av_frame_get_side_data(
            frame,
            av::AVFrameSideDataType::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA,
        );
        if !mdm.is_null()
            && (*mdm).size as usize >= core::mem::size_of::<AvMasteringDisplayMetadata>()
            && (*mdm)
                .data
                .cast::<AvMasteringDisplayMetadata>()
                .is_aligned()
            && let Some(m) = ((*mdm).data as *const AvMasteringDisplayMetadata).as_ref()
        {
            if m.has_luminance != 0 && m.max_luminance.den > 0 {
                hdr.max_luma = m.max_luminance.num as f32 / m.max_luminance.den as f32;
                // Both libraries express mastering luminance in cd/m².
                if m.min_luminance.den > 0 {
                    hdr.min_luma = m.min_luminance.num as f32 / m.min_luminance.den as f32;
                }
            }
            if m.has_primaries != 0 {
                // [primary][xy]: 0=R, 1=G, 2=B; xy: 0=x, 1=y.
                let xy = |p: usize, c: usize| -> f32 {
                    let r = m.display_primaries[p][c];
                    if r.den > 0 {
                        r.num as f32 / r.den as f32
                    } else {
                        0.0
                    }
                };
                let wp = |c: usize| -> f32 {
                    let r = m.white_point[c];
                    if r.den > 0 {
                        r.num as f32 / r.den as f32
                    } else {
                        0.0
                    }
                };
                hdr.prim = placebo::pl_raw_primaries {
                    red: placebo::pl_cie_xy {
                        x: xy(0, 0),
                        y: xy(0, 1),
                    },
                    green: placebo::pl_cie_xy {
                        x: xy(1, 0),
                        y: xy(1, 1),
                    },
                    blue: placebo::pl_cie_xy {
                        x: xy(2, 0),
                        y: xy(2, 1),
                    },
                    white: placebo::pl_cie_xy { x: wp(0), y: wp(1) },
                };
            }
        }

        let clm = av::av_frame_get_side_data(
            frame,
            av::AVFrameSideDataType::AV_FRAME_DATA_CONTENT_LIGHT_LEVEL,
        );
        if !clm.is_null()
            && (*clm).size as usize >= core::mem::size_of::<AvContentLightMetadata>()
            && let Some(c) = ((*clm).data as *const AvContentLightMetadata).as_ref()
        {
            hdr.max_cll = c.max_cll as f32;
            hdr.max_fall = c.max_fall as f32;
        }
    }
}

/// Поворот AVStream (градусы против часовой) -> PL_ROTATION_N.
fn rotation_of(deg: f64) -> c_int {
    // common.h defines pl_rotation as signed quarter turns. The anonymous
    // PL_ROTATION_* constants have target-dependent enum signedness.
    ((deg / 90.0).round() as c_int).rem_euclid(4)
}

// pl_frame.crop can be reversed independently of negative plane strides.
// Convert display reflections to source axes before the logical rotation.
fn reflect_source(rect: &mut placebo::pl_rect2df, q: u8, horizontal: bool, vertical: bool) {
    let (x, y) = if q % 2 == 1 {
        (vertical, horizontal)
    } else {
        (horizontal, vertical)
    };
    if x {
        std::mem::swap(&mut rect.x0, &mut rect.x1);
    }
    if y {
        std::mem::swap(&mut rect.y0, &mut rect.y1);
    }
}

/// Итоговая логическая ориентация (четверти CW: метаданные + пользователь)
/// -> PL_ROTATION_N. Одна конвенция с [`rotation_of`].
fn rotation_for(quarters: u8) -> c_int {
    rotation_of(f64::from(quarters % 4) * 90.0)
}

/// FFmpeg emits decoded frames in presentation order. Keep the two
/// candidates bracketing the boundary, even during long GOP preroll.
#[derive(Debug, Clone, Copy)]
enum StepRequest {
    Seek(u64),
    Previous(u64),
    Next(u64),
}

impl StepRequest {
    fn boundary(self) -> u64 {
        match self {
            Self::Seek(t) => t,
            Self::Previous(t) => t.saturating_sub(1),
            Self::Next(t) => t.saturating_add(1),
        }
    }

    fn candidate(self, pts: impl Iterator<Item = u64>) -> Option<usize> {
        let boundary = self.boundary();
        let mut last = None;
        for (i, t) in pts.enumerate() {
            if matches!(self, Self::Next(_)) {
                if t >= boundary {
                    return Some(i);
                }
            } else if t > boundary {
                // A stream with a positive origin can start after a seek.
                return last.or(Some(0));
            }
            last = Some(i);
        }
        last // stay on the last frame at EOF
    }
}

/// Снимок кадра для экспорта (передаётся в `media::snapshot`).
pub struct SnapshotCapture {
    /// Ref'нутая копия показанного кадра.
    pub frame: ffi::AvFrame,
    /// Кроп в пикселях исходного кадра (None — весь кадр).
    pub crop: Option<FrameRect>,
    /// Итоговые четверти поворота (метаданные + пользовательские, CW).
    pub quarters: u8,
    pub flip_h: bool,
    pub flip_v: bool,
    /// Цветокоррекция (нейтральная при «До/После»).
    pub color: ColorAdjustment,
}

/// Identity of the currently displayed full-frame miniature. The Arc is
/// unique to a media session. A result may lag PTS while playing, but must
/// not cross a seek/source/orientation/geometry boundary.
#[derive(Clone, Debug)]
pub(crate) struct MinimapKey {
    session: Arc<AtomicU64>,
    serial: u64,
    pts_us: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) sar: f32,
    pub(crate) quarters: u8,
    pub(crate) flip_h: bool,
    pub(crate) flip_v: bool,
    crop: Option<CropRect>,
    aspect: AspectMode,
}

impl MinimapKey {
    pub(crate) fn same_context(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.session, &other.session)
            && self.serial == other.serial
            && self.width == other.width
            && self.height == other.height
            && self.sar.to_bits() == other.sar.to_bits()
            && self.quarters == other.quarters
            && self.flip_h == other.flip_h
            && self.flip_v == other.flip_v
            && self.crop == other.crop
            && self.aspect == other.aspect
    }
}

impl PartialEq for MinimapKey {
    fn eq(&self, other: &Self) -> bool {
        self.same_context(other) && self.pts_us == other.pts_us
    }
}

/// One reference-counted CPU-backed frame, processed by the caller's worker.
/// No file open, seek, GPU readback or full-size raster allocation.
pub(crate) struct MinimapCapture {
    pub(crate) key: MinimapKey,
    pub(crate) frame: ffi::AvFrame,
}

/// OpenGL выдаёт RGBA снизу вверх, PPM хранит RGB сверху вниз.
fn write_ppm(out: &mut impl Write, w: u32, h: u32, rgba: &[u8]) -> io::Result<()> {
    write!(out, "P6\n{w} {h}\n255\n")?;
    let mut rgb = Vec::with_capacity(w as usize * 3);
    for row in rgba.rchunks_exact(w as usize * 4) {
        rgb.clear();
        for pixel in row.as_chunks::<4>().0 {
            rgb.extend_from_slice(&pixel[..3]);
        }
        out.write_all(&rgb)?;
    }
    out.flush()
}

pub(crate) type DisplayPixels = anyhow::Result<(u32, u32, Vec<u8>)>;
pub(crate) const DISPLAY_TIMEOUT: Duration = Duration::from_secs(5);

struct DisplayRequest {
    serial: u64,
    requested: Instant,
    sender: crossbeam_channel::Sender<DisplayPixels>,
}

impl DisplayRequest {
    fn read(self, guard: &GlStateGuard<'_>, serial: u64) {
        if serial != self.serial || self.requested.elapsed() >= DISPLAY_TIMEOUT {
            return;
        }
        let [x, y, w, h] = guard.viewport();
        // One 8K RGBA8 surface at most. Koma renders at the origin.
        let result =
            if x == 0 && y == 0 && w > 0 && h > 0 && i64::from(w) * i64::from(h) <= 8192 * 4320 {
                guard.read_rgba()
            } else {
                Err(anyhow::anyhow!("Размер области видео не поддерживается"))
            };
        let _ = self.sender.try_send(result);
    }
}

/// Видео-пасс. Живёт в `Renderer` (UI-поток), кадры приходят из очереди
/// видеосессии.
pub struct VideoPass {
    source: Option<VideoSource>,
    /// Буфер переупорядочивания кадров (после pull из очереди сессии).
    queue: VecDeque<VideoFrame>,
    current: Option<Current>,
    display_shot: Option<DisplayRequest>,
    /// pl_gpu, сохранённый при первой загрузке — для уничтожения в Drop.
    gpu: Option<placebo::pl_gpu>,
    /// Кэш текстур планов текущей геометрии: переиспользуется между кадрами
    /// (пересоздание только при смене формата/размера). Создание/удаление
    /// GL-текстур на каждый кадр — источник дёрганий (mem-manager драйвера).
    tex_cache: Vec<placebo::pl_tex>,
    /// Смена файла из UI откладывает освобождение до current-контекста.
    pending_tex: Vec<placebo::pl_tex>,
    /// Геометрия кэша: (формат, ширина, высота).
    tex_key: Option<(c_int, u32, u32)>,
    /// PTS последнего показанного кадра (защита от показа более старого
    /// кадра при любой регрессии в очереди — «отмотка» назад).
    last_shown_pts: Option<u64>,
    /// Часы на предыдущей отрисовке (детектор замерших часов —
    /// осушение аудиокольца / остановка cpal).
    last_clock_us: Option<u64>,
    /// Локальные `Instant`-часы для видео без аудиопотока.
    wall_last: Option<Instant>,
    audio_deadline: Option<AudioDeadline>,
    /// Суммарно отброшено кадров (поздних/устаревших) — для лога.
    dropped: u64,
    late_replacements: u64,
    source_start_draw: u64,
    /// Логирован ли уже первый показ (диагностика запуска).
    first_displayed: bool,
    /// Субтитровый слой (libass + атлас-оверлеи).
    subs: Option<Subtitles>,
    /// Диагностика: KOMA_SHOT=<N>, путь KOMA_SHOT_PATH или временная папка.
    shot_at: Option<u64>,
    /// Счётчик отрисованных кадров.
    rendered: u64,
    /// Разобранные пользовательские шейдеры (`pl_mpv_user_shader_parse`),
    /// принадлежат текущему gpu.
    user_hooks: Vec<*const placebo::pl_hook>,
    /// ICC-профиль монитора (`pl_icc_open`), применяется к target-кадру.
    icc: Option<placebo::pl_icc_object>,
    /// Гейт старта сессии: `Some(момент старта ожидания)` — часы воспроизве-
    /// дения стоят на паузе до готовности первого видеокадра (иначе
    /// audio-clock уходит вперёд, пока декодер раскачивается, и первые кадры
    /// отбрасываются как «опоздавшие»). Снимается в `render` по первому кадру
    /// текущего поколения или по страховочному таймауту.
    gate: Option<Instant>,
    /// Пауза, запрошенная пользователем (отличается от «часов на паузе»
    /// гейта: снятие гейта не должно расталкивать нарочитую паузу).
    user_pause: bool,
    /// Телеметрия: момент предыдущего `render` (интервалы BeforeRendering).
    last_render: Option<Instant>,
    /// Телеметрия: длительность предыдущей отрисовки (мкс) — признак того,
    /// что пауза между `render` объясняется тяжёлым предыдущим кадром.
    last_render_us: u64,
    /// Фактический пиксельный формат показанного кадра (панель «ⓘ»):
    /// после переноса hw-кадров это NV12/P010, а не «vaapi» из codecpar.
    shown_pix_fmt: Option<String>,
    /// Неразрушающие правки (геометрия + цвет). «До/После» игнорирует их.
    edits: VideoEdits,
    viewport_view: VideoView,
    viewport_suspended: bool,
    last_viewport: Option<(f32, f32)>,
    /// Удержание «До/После» (`\`): рисуем кадр БЕЗ правок пользователя.
    compare: bool,
    /// Активный покадровый шаг (ожидание кадров нового поколения).
    pending_step: Option<StepRequest>,
    pub(crate) caption_limit: f32,
    // While stepping CPAL stays paused. Re-anchor its decoded PCM on resume.
    step_resume: Option<u64>,
    /// GL-инфраструктура цветокоррекции (создаётся лениво при первой правке
    /// цвета; программы компилируются один раз).
    color_gfx: VideoColorGfx,
}

impl VideoPass {
    pub fn new() -> Self {
        // Диагностика визуального рендера: KOMA_SHOT=<N> сохраняет N-й кадр.
        let shot_at = std::env::var("KOMA_SHOT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        Self {
            source: None,
            queue: VecDeque::new(),
            current: None,
            display_shot: None,
            gpu: None,
            tex_cache: Vec::new(),
            pending_tex: Vec::new(),
            tex_key: None,
            last_shown_pts: None,
            last_clock_us: None,
            wall_last: None,
            audio_deadline: None,
            dropped: 0,
            late_replacements: 0,
            source_start_draw: 0,
            first_displayed: false,
            subs: None,
            shot_at,
            rendered: 0,
            user_hooks: Vec::new(),
            icc: None,
            gate: None,
            user_pause: false,
            last_render: None,
            last_render_us: 0,
            shown_pix_fmt: None,
            edits: VideoEdits::default(),
            viewport_view: VideoView::default(),
            viewport_suspended: false,
            last_viewport: None,
            compare: false,
            pending_step: None,
            caption_limit: 1.0,
            step_resume: None,
            color_gfx: VideoColorGfx::default(),
        }
    }

    /// Обновить правки (геометрия + цвет). Применяются на ближайшей
    /// отрисовке без пересоздания VideoSession (GPU-only).
    pub fn set_edits(&mut self, edits: VideoEdits) {
        self.edits = edits;
    }

    pub(crate) fn viewport_percent(&self) -> i32 {
        self.viewport_view.percent()
    }

    pub(crate) fn adjust_viewport(&mut self, zoom: i32, x: i32, y: i32) {
        if !self.viewport_suspended {
            self.viewport_view.adjust(zoom, x, y);
        }
    }

    pub(crate) fn set_viewport_percent(&mut self, percent: i32) {
        if !self.viewport_suspended {
            self.viewport_view.set_percent(percent);
        }
    }

    pub(crate) fn set_viewport_suspended(&mut self, suspended: bool) {
        self.viewport_suspended = suspended;
    }

    fn viewport_dest(
        &self,
        frame: (f32, f32),
        crop: Option<FrameRect>,
        sar: f32,
        q: u8,
        aspect: AspectMode,
        viewport: (f32, f32),
    ) -> (f32, f32, f32, f32) {
        let (w, h) = crop.map_or(frame, |rect| (rect.width(), rect.height()));
        let base = dest_rect_edits(w, h, sar, q, aspect, viewport.0, viewport.1);
        if self.viewport_suspended {
            base
        } else {
            self.viewport_view.apply(base, viewport.0, viewport.1)
        }
    }

    pub(crate) fn minimap_key(&self) -> Option<MinimapKey> {
        if self.viewport_suspended || !self.first_displayed {
            return None;
        }
        let source = self.source.as_ref()?;
        let current = self.current.as_ref()?;
        let serial = source.serial.load(Ordering::Acquire);
        if current.frame.serial != serial {
            return None;
        }
        // SAFETY: this live retained frame owns the AVFrame header. Only
        // dimensions are read, and a worker gets its own AVFrame reference.
        let frame = unsafe { &*current.frame.frame.as_ptr() };
        let (width, height) = (
            u32::try_from(frame.width).ok()?,
            u32::try_from(frame.height).ok()?,
        );
        if width == 0 || height == 0 {
            return None;
        }
        let neutral = VideoEdits::default();
        let edits = if self.compare { &neutral } else { &self.edits };
        let sar = source.info.sar;
        Some(MinimapKey {
            session: source.serial.clone(),
            serial,
            pts_us: current.frame.pts_us,
            width,
            height,
            sar: if sar.is_finite() && sar > 0.0 {
                sar
            } else {
                1.0
            },
            quarters: combined_quarters(source.info.rotation_deg, edits.quarter_turns),
            flip_h: edits.flip_h,
            flip_v: edits.flip_v,
            crop: edits.crop,
            aspect: edits.aspect,
        })
    }

    pub(crate) fn minimap_capture(&self) -> Option<MinimapCapture> {
        let key = self.minimap_key()?;
        let mut frame = ffi::AvFrame::new();
        // SAFETY: the decoder's current CPU-backed frame remains owned by
        // VideoPass, av_frame_ref creates an independently-owned reference.
        if unsafe {
            av::av_frame_ref(
                frame.as_mut_ptr(),
                self.current.as_ref()?.frame.frame.as_ptr(),
            )
        } < 0
        {
            return None;
        }
        Some(MinimapCapture { key, frame })
    }

    pub(crate) fn viewport_geometry(&self) -> Option<ViewportGeometry> {
        let key = self.minimap_key()?;
        let viewport = self.last_viewport?;
        let source = self.source.as_ref()?;
        let neutral = VideoEdits::default();
        let edits = if self.compare { &neutral } else { &self.edits };
        let dest = self.viewport_dest(
            (key.width as f32, key.height as f32),
            edits.frame_crop(key.width, key.height),
            key.sar,
            key.quarters,
            key.aspect,
            viewport,
        );
        let crop = edits
            .crop_draft(source.info.rotation_deg)
            .unwrap_or(CropRect::new(0.0, 0.0, 1.0, 1.0));
        ViewportGeometry::new(dest, viewport.0, viewport.1, crop)
    }

    pub(crate) fn pan_viewport_to(&mut self, x: f32, y: f32) -> bool {
        if self.viewport_suspended || self.viewport_percent() == 100 {
            return false;
        }
        let Some((x, y)) = self
            .viewport_geometry()
            .and_then(|g| g.pan_for_center(x, y))
        else {
            return false;
        };
        self.viewport_view.set_pan_normalized(x, y);
        true
    }

    /// Удержание «До/После»: отображать кадр без правок пользователя
    /// (метаданные поворота сохраняются — это часть источника).
    pub fn set_compare(&mut self, on: bool) {
        self.compare = on;
    }

    pub fn step_anchor(&self) -> Option<u64> {
        // Coalesce key repeats until there is another real frame to step from.
        self.last_shown_pts.filter(|_| self.pending_step.is_none())
    }

    pub fn begin_step(&mut self, anchor: u64, forward: bool) {
        self.on_seek();
        self.on_sub_seek();
        self.pending_step = Some(if forward {
            StepRequest::Next(anchor)
        } else {
            StepRequest::Previous(anchor)
        });
        self.step_resume = Some(anchor);
        // Keep relative commands tied to the frame, never to demux preroll.
        if let Some(src) = &self.source {
            src.clock.set_position_us(anchor);
        }
    }

    pub fn step_resume_pts(&self) -> Option<u64> {
        self.step_resume
    }

    /// The next successful media draw for this source and seek serial.
    /// No GL handles or references cross the worker boundary.
    pub(crate) fn request_display(
        &mut self,
        path: &std::path::Path,
    ) -> Option<Receiver<DisplayPixels>> {
        let source = self.source.as_ref()?;
        let serial = source.serial.load(Ordering::Acquire);
        if path != source.path
            || self.current.as_ref()?.frame.serial != serial
            || self
                .display_shot
                .as_ref()
                .is_some_and(|s| s.requested.elapsed() < DISPLAY_TIMEOUT)
        {
            return None;
        }
        let (sender, receiver) = crossbeam_channel::bounded(1);
        self.display_shot = Some(DisplayRequest {
            serial,
            sender,
            requested: Instant::now(),
        });
        Some(receiver)
    }

    /// Захват показанного кадра для снимка: `av_frame_ref` (дёшево, без
    /// декодирования) + текущие правки. None — кадра нет / ref не удался.
    pub fn snapshot_capture(&self, source_pixels: bool) -> Option<SnapshotCapture> {
        let cur = self.current.as_ref()?;
        let mut frame = ffi::AvFrame::new();
        // SAFETY: ref текущего кадра (он жив в self.current до возврата).
        let code = unsafe { av::av_frame_ref(frame.as_mut_ptr(), cur.frame.frame.as_ptr()) };
        if code < 0 {
            tracing::warn!(target: "video", code, "снимок: av_frame_ref не удался");
            return None;
        }
        // A source PNG preserves the coded raster, including its original
        // orientation. Both modes use the same matrix/range conversion.
        if source_pixels {
            return Some(SnapshotCapture {
                frame,
                crop: None,
                quarters: 0,
                flip_h: false,
                flip_v: false,
                color: ColorAdjustment::default(),
            });
        }
        let edits = if self.compare {
            VideoEdits::default()
        } else {
            self.edits.clone()
        };
        // Разрешение могло измениться после открытия потока.
        // SAFETY: av_frame_ref успешно зафиксировал текущий кадр.
        let captured = unsafe { &*frame.as_ptr() };
        let (w, h) = (captured.width.max(0) as u32, captured.height.max(0) as u32);
        let meta_deg = self.source.as_ref().map_or(0.0, |s| s.info.rotation_deg);
        let quarters = combined_quarters(meta_deg, edits.quarter_turns);
        let crop = edits.frame_crop(w, h);
        Some(SnapshotCapture {
            frame,
            crop,
            quarters,
            flip_h: edits.flip_h,
            flip_v: edits.flip_v,
            color: edits.color,
        })
    }

    /// Дамп отрисованного кадра в PPM (диагностика; GL-контекст current).
    fn maybe_capture(&self, guard: &GlStateGuard<'_>) {
        if self.shot_at != Some(self.rendered) {
            return;
        }
        let (w, h, rgba) = match guard.read_rgba() {
            Ok(frame) => frame,
            Err(err) => {
                tracing::warn!(target: "video", error = %err, "KOMA_SHOT: чтение кадра не удалось");
                return;
            }
        };
        let atlas = self.subs.as_ref().and_then(|subs| {
            let ovl = subs.overlays.as_ref()?;
            tracing::info!(
                target: "video",
                overlays = ovl.overlays.len(),
                atlas = format!("{}x{}", ovl.atlas_w, ovl.atlas_h),
                first_part = ?ovl.parts.first().map(|p| (p.dst.x0, p.dst.y0, p.dst.x1, p.dst.y1, p.src.x0, p.src.y0)),
                "KOMA_SHOT: оверлеи"
            );
            Some((ovl.atlas_w, ovl.atlas_h, subs.atlas_buf.clone()))
        });
        let rendered = self.rendered;
        // Одноразовая диагностика. В рабочий поток уходят только копии байтов.
        let worker = std::thread::Builder::new().name("koma-shot".into()).spawn(move || {
            let mut path = std::env::var_os("KOMA_SHOT_PATH").map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join(format!("koma-shot-{rendered}.ppm")));
            let shot = std::fs::File::create_new(&path)
                .and_then(|mut file| write_ppm(&mut file, w, h, &rgba));
            if let Err(err) = shot {
                tracing::warn!(target: "video", path = %path.display(), error = %err, "KOMA_SHOT: запись не удалась");
                return;
            }
            tracing::info!(target: "video", path = %path.display(), "KOMA_SHOT: кадр сохранён");
            if let Some((aw, ah, data)) = atlas {
                path.add_extension("atlas.pgm");
                let result = std::fs::File::create_new(&path).and_then(|mut file| {
                    write!(file, "P5\n{aw} {ah}\n255\n")?;
                    file.write_all(&data)
                });
                if let Err(err) = result {
                    tracing::warn!(target: "video", path = %path.display(), error = %err, "KOMA_SHOT: запись атласа не удалась");
                }
            }
        });
        if let Err(err) = worker {
            tracing::warn!(target: "video", error = %err, "KOMA_SHOT: поток записи не запущен");
        }
    }

    /// Подключить источник кадров (новая видеосессия).
    pub fn set_source(&mut self, source: VideoSource) {
        tracing::info!(
            target: "video",
            path = %source.path.display(),
            width = source.info.width,
            height = source.info.height,
            has_audio = source.info.has_audio,
            "VideoPass: источник кадров подключён"
        );
        self.clear();
        self.source = Some(source);
        // Гейт старта: часы пускаются только после первого кадра (render).
        self.gate = Some(Instant::now());
    }

    /// Пауза, запрошенная пользователем (UI): снимая гейт старта, не
    /// расталкиваем нарочитую паузу.
    pub fn on_pause_changed(&mut self, paused: bool) {
        self.user_pause = paused;
        self.wall_last = None;
        self.audio_deadline = None;
    }

    /// Keep the clock stopped through first-frame upload, shader compilation
    /// and UI composition. AfterRendering still precedes physical scanout.
    pub fn after_rendering(&mut self) {
        if self.first_displayed
            && self.gate.take().is_some()
            && !self.user_pause
            && let Some(src) = &self.source
        {
            src.clock.set_paused(false);
            self.advance_wall();
        }
    }

    /// Подключить субтитровый слой: вшитые шрифты, заголовок ASS-дорожки
    /// (CodecPrivate), внешний файл и канал событий.
    pub fn set_sub_context(
        &mut self,
        fonts: &[(String, Vec<u8>)],
        sub_extradata: Option<Vec<u8>>,
        external: Option<&ExternalSub>,
        events: Receiver<SubEvent>,
        video_w: u32,
        video_h: u32,
    ) {
        let mut engine = match SubtitleEngine::new(fonts) {
            Ok(e) => e,
            Err(err) => {
                tracing::error!(target: "video", error = %err, "libass: инициализация не удалась");
                return;
            }
        };
        engine.set_frame_size(video_w as i32, video_h as i32);
        match external {
            Some(ext) => {
                engine.set_external_file(ext.bytes.clone());
                tracing::info!(target: "video", name = %ext.name, "субтитры: внешний файл подключён");
            }
            None => {
                engine.set_container_track(sub_extradata);
            }
        }
        self.clear_subtitles();
        self.subs = Some(Subtitles {
            engine,
            events,
            overlays: None,
            atlas_buf: Vec::new(),
            plain_text: None,
        });
    }

    /// Перемотка: пересборка трека субтитров (сброс дублей событий,
    /// считанных повторно после отката позиции) и дренаж канала.
    pub fn on_sub_seek(&mut self) {
        let Some(subs) = &mut self.subs else { return };
        // The channel may already contain new-generation cues.
        subs.plain_text = None;
        subs.engine.reset_after_seek();
        if let Some(overlay) = subs.overlays.take() {
            self.pending_tex.push(overlay.atlas);
        }
    }

    // The usual UI tick stops while paused. Refresh the text projection
    // directly on the command, leaving the decoder and playback clock alone.
    pub fn paused_subtitle(&mut self, pos_us: u64, delay_ms: i32) -> Option<String> {
        let subs = self.subs.as_mut()?;
        subs.engine.set_mode(settings::global().sub_mode());
        subs.plain_text =
            subtitle_time(pos_us, delay_ms).and_then(|time| subs.engine.plain_text(time));
        subs.plain_text.clone()
    }

    /// Чистый текст субтитров текущего кадра (PlainText — для Slint UI).
    pub fn subtitle_text(&self) -> Option<String> {
        self.subs.as_ref().and_then(|s| s.plain_text.clone())
    }

    /// Есть ли активное видео (UI: курсор, таймеры).
    pub fn has_video(&self) -> bool {
        self.source.is_some()
    }

    /// Пауза (по часам; UI-таймер не запрашивает перерисовки).
    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.clock.is_paused())
    }

    /// Конец видео-потока (для авто-переключения плейлиста).
    #[allow(dead_code)]
    pub fn is_ended(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|s| s.ended.load(Ordering::Acquire) == s.serial.load(Ordering::Acquire))
    }

    pub fn playback_drained(&self) -> bool {
        self.pending_step.is_none()
            && self.queue.is_empty()
            && self.source.as_ref().is_some_and(|s| s.frame_rx.is_empty())
    }

    /// Информация о видео (для UI).
    #[allow(dead_code)]
    pub fn info(&self) -> Option<&VideoInfo> {
        self.source.as_ref().map(|s| &s.info)
    }

    /// Фактический пиксельный формат показанного кадра (панель «ⓘ»):
    /// после переноса hw-кадров это NV12/P010, а не «vaapi» из codecpar.
    /// Очищается при смене источника.
    pub fn shown_pix_fmt(&self) -> Option<&str> {
        self.shown_pix_fmt.as_deref()
    }

    /// Sample only on demand. PTS minus the live master can include time
    /// since the previous submission. No presentation fence is implied.
    pub fn diagnostics(&self, hardware: bool) -> String {
        let Some(src) = &self.source else {
            return String::new();
        };
        let quality = match settings::global().quality() {
            settings::Quality::Fast => "Быстрый",
            settings::Quality::Default => "Стандартный",
            settings::Quality::High => "Высокий",
        };
        let backend = if self.last_shown_pts.is_none() {
            "…"
        } else if src.info.system_decoder {
            "Media Foundation"
        } else if hardware {
            crate::media::hwaccel::backend_name()
        } else {
            "software"
        };
        let master = if src.has_audio_stream && !src.clock.audio_ended() {
            "Аудио"
        } else {
            "Таймер"
        };
        let now = src.clock.position_us() as f64 / 1000.;
        let pts = self.last_shown_pts.map_or_else(
            || "…".into(),
            |us| {
                let frame = us as f64 / 1000.;
                format!("{frame:.1} мс   Δ {:+.1} мс", frame - now)
            },
        );
        format!(
            "{} · {backend} · {}\n{quality}   ×{:.2}   {master} {now:.1} мс\nPTS {pts}\nОчередь {} + {}   CPU {:.2} мс\nОтрисовки видео {}   Опоздания {}",
            src.info.vcodec,
            self.shown_pix_fmt().unwrap_or("…"),
            src.clock.speed(),
            self.queue.len(),
            src.frame_rx.len(),
            self.last_render_us as f64 / 1000.,
            self.rendered - self.source_start_draw,
            self.late_replacements,
        )
    }

    /// Уведомление о seek: сброс локальных `Instant`-часов и монотонности
    /// показа (позиция после seek может быть ниже прежней).
    pub fn on_seek(&mut self) {
        self.display_shot = None;
        self.audio_deadline = None;
        self.queue.clear();
        self.current = None;
        self.step_resume = None;
        self.pending_step = self
            .source
            .as_ref()
            .map(|source| StepRequest::Seek(source.clock.position_us()));
        self.wall_last = None;
        self.last_shown_pts = None;
    }

    /// Очистить пасс (смена файла / остановка). Источник тоже отсоединяется
    /// (`has_video` гаснет): иначе после остановки видео `Renderer` вечным
    /// рендерил бы последний кадр (баг «фото не появляется после видео»).
    /// Субтитровый слой тоже сбрасывается: контекст подключается заново на
    /// новой сессии.
    pub fn clear(&mut self) {
        self.display_shot = None;
        self.source = None;
        self.queue.clear();
        self.current = None;
        self.pending_tex.append(&mut self.tex_cache);
        self.tex_key = None;
        self.wall_last = None;
        self.dropped = 0;
        self.late_replacements = 0;
        // The diagnostic capture index itself remains process-wide.
        self.source_start_draw = self.rendered;
        self.last_shown_pts = None;
        self.last_clock_us = None;
        self.audio_deadline = None;
        self.first_displayed = false;
        self.clear_subtitles();
        self.gate = None;
        self.user_pause = false;
        self.last_render = None;
        self.last_render_us = 0;
        self.shown_pix_fmt = None;
        // Правки и шаг — состояние конкретного файла: сбрасываются вместе с
        // сессией (новое видео открывается с нейтральным стеком).
        self.edits = VideoEdits::default();
        self.viewport_view = VideoView::default();
        self.viewport_suspended = false;
        self.last_viewport = None;
        self.compare = false;
        self.pending_step = None;
        self.step_resume = None;
    }

    fn clear_subtitles(&mut self) {
        if let Some(overlays) = self.subs.take().and_then(|subs| subs.overlays) {
            self.pending_tex.push(overlays.atlas);
        }
    }

    /// Вызывается до выбора активного пасса, даже при переходе видео → фото.
    pub fn release_pending(&mut self, gl: &glow::Context) {
        if !self.pending_tex.is_empty()
            && let Some(gpu) = self.gpu
        {
            let _guard = GlStateGuard::new(gl);
            self.destroy_pending(gpu);
        }
    }

    fn destroy_pending(&mut self, gpu: placebo::pl_gpu) {
        for mut tex in self.pending_tex.drain(..) {
            // SAFETY: текстуры сняты с показа и принадлежат текущему gpu.
            unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
        }
    }

    /// Освободить GL-ресурсы цветокоррекции (teardown: контекст умирает).
    /// Требует current-контекст — вызывается из `Renderer::teardown`.
    ///
    /// SAFETY: контекст current.
    pub unsafe fn destroy_gfx(&mut self, gl: &glow::Context) {
        // SAFETY: контекст current; объекты принадлежат пассу.
        unsafe { self.color_gfx.destroy(gl) };
    }

    /// Освободить текстуры кэша планов и атлас субтитров
    /// (teardown / пересоздание).
    pub fn destroy_tex(&mut self) {
        if let Some(gpu) = self.gpu.take() {
            settings::global().invalidate_gpu_resources();
            self.destroy_pending(gpu);
            self.destroy_frame_texs(gpu);
            self.drop_sub_overlays(gpu);
            // Пользовательские шейдеры привязаны к gpu — пересоздать при
            // новом контексте.
            for hook in self.user_hooks.drain(..) {
                // SAFETY: хук разобран pl_mpv_user_shader_parse в этом gpu.
                unsafe { placebo::pl_mpv_user_shader_destroy(&mut { hook }) };
            }
            if let Some(icc) = self.icc.take() {
                let mut icc: placebo::pl_icc_object = icc;
                // SAFETY: единственная ссылка на объект ICC.
                unsafe { placebo::pl_icc_close(&mut icc) };
            }
        }
    }

    /// Уничтожить кэш текстур планов (GL-команды упорядочены в контексте:
    /// предыдущие отрисовки, читавшие эти текстуры, уже выполнены).
    fn destroy_frame_texs(&mut self, gpu: placebo::pl_gpu) {
        self.current = None;
        for tex in self.tex_cache.drain(..) {
            let mut tex = tex;
            // SAFETY: единственная обёртка pl_tex для этой текстуры.
            unsafe { placebo::pl_tex_destroy(gpu, &mut tex) };
        }
        self.tex_key = None;
    }

    /// Продвижение часов без аудиопотока (системные `Instant`-часы).
    /// Вызывается таймером UI и рендером.
    fn advance_wall(&mut self) {
        let Some(src) = self.source.as_ref() else {
            return;
        };
        if (src.has_audio_stream && !src.clock.audio_ended()) || src.clock.is_paused() {
            self.wall_last = None;
            return;
        }
        let now = Instant::now();
        match self.wall_last {
            Some(last) => {
                let delta_us = now.saturating_duration_since(last).as_micros() as u64;
                // rate = 1e6: add_samples_played интерпретирует delta как мкс.
                src.clock.add_samples_played(delta_us, 1_000_000);
                self.wall_last = Some(now);
            }
            None => self.wall_last = Some(now),
        }
    }

    /// Задержка до следующей перерисовки (вызывается таймером UI).
    ///
    /// - `None` — перерисовки не нужны: таймер спит (пауза, нет видео, конец);
    ///   перезапуск через `start_video_timer` (toggle-play / новое видео).
    /// - `ZERO` — рисовать немедленно: кадр «на время» или гейт старта
    ///   (первый кадр должен выйти на экран до пуска часов).
    /// - положительная — момент показа головы очереди (`next_pts - clock`):
    ///   перерисовка планируется под реальный интервал кадров, а не под
    ///   фиксированный тик.
    pub fn redraw_delay(&mut self) -> Option<Duration> {
        let src = self.source.as_ref()?;
        // Покадровый шаг: опрашиваем конвейер, пока кадры нового поколения
        // не добраны (шаг выполняется на паузе — до проверки user_pause).
        if self.pending_step.is_some() {
            // Even if demux is backpressured, let render release a playing
            // startup gate at its deadline. A deliberate pause stays paused.
            let expired = self
                .gate
                .is_some_and(|start| start.elapsed() >= GATE_TIMEOUT);
            return Some(if !src.frame_rx.is_empty() || self.is_ended() || expired {
                Duration::ZERO
            } else {
                Duration::from_micros(STEP_POLL)
            });
        }
        if self.user_pause {
            return None;
        }
        if self.gate.is_some() {
            // Гейт старта: рисуем как можно раньше — render разрешит гейт.
            return Some(Duration::ZERO);
        }
        let clock = Arc::clone(&src.clock);
        let ended = self.is_ended();
        let delivered = !src.frame_rx.is_empty();
        if clock.is_paused() {
            return None;
        }
        self.advance_wall();
        if self.queue.is_empty() {
            // Кадров нет: если видео не закончилось — опрашиваем дальше.
            return if delivered {
                Some(Duration::ZERO)
            } else {
                (!ended).then_some(VIDEO_TICK)
            };
        }
        // Only pace the request. Selection and late drops in render() still
        // use the unfiltered master, including after a delayed event loop.
        let clock_us = if self.source.as_ref()?.has_audio_stream && !clock.audio_ended() {
            AudioDeadline::sample(&mut self.audio_deadline, &clock, Instant::now())
        } else {
            clock.position_us()
        };
        let head = self.queue.front()?;
        if head.pts_us <= clock_us.saturating_add(EARLY_SLACK_US) {
            Some(Duration::ZERO)
        } else {
            // До показа головы: медиа-интервал делится на скорость
            // (wall_delay = (pts - clock) / speed): на 2x-4x перерисовки
            // приходят чаще (без тормозов), на 0.25x-0.5x — реже (без спама
            // лишними кадрами). Пределы — против спина и сна мимо конца.
            let in_us = wall_delay_us(
                head.pts_us,
                clock_us.saturating_add(EARLY_SLACK_US),
                clock.speed(),
            );
            Some(Duration::from_micros(in_us.clamp(4_000, 50_000)))
        }
    }

    /// Рендер текущего кадра через libplacebo: pull очереди, A/V-синхронная
    /// выкладка, загрузка в GPU и `pl_render_image`. Вызывается из
    /// `BeforeRendering` (GL current). Возвращает `true`, если кадр
    /// отрисован.
    pub fn render(&mut self, ctx: &PlaceboContext, gl: &glow::Context) -> anyhow::Result<bool> {
        // An unsuccessful or missing draw drops the sender and cancels the save.
        let shot = self.display_shot.take();
        let t_render = Instant::now();
        let guard = GlStateGuard::new(gl);
        // gpu/шейдеры/ICC до заёма `self.source` (update_* требуют &mut self).
        let gpu = ctx.gpu;
        if self.gpu.is_none() {
            self.gpu = Some(gpu);
        }
        self.update_user_shaders(gpu);
        self.update_icc(ctx.log());

        let Some(src) = self.source.as_ref() else {
            return Ok(false);
        };
        // Клоны хэндлов источника: заём `src` заканчивается здесь (ниже
        // требуются `&mut self` вызовы).
        let clock = Arc::clone(&src.clock);
        let frame_rx = src.frame_rx.clone();
        let cur_serial = src.serial.load(Ordering::Relaxed);

        // Телеметрия пауз рендера. Штатные паузы (VFR-кадры, тик таймера
        // 8 мс, ожидание раннего кадра) не логируются; предупреждение —
        // только о реальном отставании:
        // - часы не двинулись между отрисовками за >100 мс при играющем
        //   аудио — кольцо осушилось (демультиплексор/декодер не успевают)
        //   либо cpal-поток остановился;
        // - предыдущая отрисовка затянулась (>25 мс) — BeforeRendering
        //   вытеснял кадровые интервалы;
        // - голова очереди опоздала к часам >50 мс и всё ещё ждёт в очереди
        //   (не показана и не отброшена — пропуск кадра не зафиксирован).
        // Большой `gap` при нормальной синхронизации — естественная статичная
        // пауза VFR-видео: голова ждёт своего PTS, опоздание — 2–9 мс, это
        // не сбой (раньше `ahead_us == 0` ложно срабатывал именно здесь).
        if self.rendered > 0
            && let Some(last) = self.last_render
            && let gap = last.elapsed()
            && gap > Duration::from_millis(100)
            && !clock.is_paused()
        {
            let clock_us = clock.position_us();
            let head_pts_us = self.queue.front().map(|f| f.pts_us);
            let head_late_us = head_pts_us.map_or(0, |p| clock_us.saturating_sub(p));
            let clock_stalled = self.last_clock_us == Some(clock_us);
            let head_stuck = head_pts_us.is_some() && head_late_us > LATE_WARN_US;
            if clock_stalled || self.last_render_us / 1000 > SLOW_RENDER_MS || head_stuck {
                tracing::warn!(
                    target: "video",
                    gap_ms = gap.as_millis() as u64,
                    render_ms = self.last_render_us / 1000,
                    queue = self.queue.len(),
                    clock_us,
                    head_pts_us = ?head_pts_us,
                    head_late_us,
                    clock_stalled,
                    "видео: сбой отрисовки (часы стоят, отрисовка затянулась или кадр не показан вовремя)"
                );
            }
        }
        self.last_clock_us = Some(clock.position_us());

        let viewport = guard.viewport();
        let fbo = guard.current_fbo();
        let (vp_w, vp_h) = (viewport[2], viewport[3]);

        // Фоновая заливка (letterbox), как в ImagePass.
        unsafe {
            gl.clear_color(
                CLEAR_COLOR[0],
                CLEAR_COLOR[1],
                CLEAR_COLOR[2],
                CLEAR_COLOR[3],
            );
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        if vp_w <= 0 || vp_h <= 0 {
            drop(guard);
            return Ok(false);
        }

        let mut paused = clock.is_paused();
        let mut upload_us = None;
        let clock_us = clock.position_us();

        // ---- Pull: очередь сессии -> буфер показа ----
        // Во время гейта старта pull идёт и при «паузе» часов: первый кадр
        // должен быть загружен, чтобы разрешить гейт и пустить часы.
        // Граница запаса: не выгребать кадры дальше LOOKAHEAD от часов и
        // не держать больше REORDER_CAP. Раньше pull дренировал канал
        // целиком, а переполнение вытесняло самый ранний (ближайший к
        // показу) кадр — декодер убегал на секунды вперёд, и видео
        // замирало до подхода часов (см. телеметрию ahead_us).
        if (!paused || self.gate.is_some()) && self.pending_step.is_none() {
            loop {
                if self.queue.len() >= REORDER_CAP {
                    break;
                }
                if let Some(back) = self.queue.back()
                    && back.pts_us >= clock_us.saturating_add(LOOKAHEAD_US)
                {
                    break;
                }
                match frame_rx.try_recv() {
                    Ok(FrameMsg::Frame(f)) => {
                        if f.serial != cur_serial {
                            // Устаревшее поколение (после seek) — дроп.
                            self.dropped += 1;
                            tracing::trace!(target: "koma_frame", serial = f.serial, pts_us = f.pts_us, "stale generation");
                            continue;
                        }
                        self.queue.push_back(f);
                    }
                    Ok(FrameMsg::Eof(_)) => break,
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }

        // ---- Гейт старта: пуск часов после готовности первого кадра ----
        // Аудио-декодер и RT-колбэк стоят, пока часы на паузе: сначала кадр
        // загружается, потом часы идут с нуля — первые кадры не «опаздывают».
        if let Some(t0) = self.gate {
            let ready = self
                .current
                .as_ref()
                .is_some_and(|c| c.frame.serial == cur_serial)
                || self.queue.front().is_some_and(|f| f.serial == cur_serial);
            let expired = t0.elapsed() >= GATE_TIMEOUT;
            if ready
                && !expired
                && self
                    .queue
                    .front()
                    .is_some_and(|frame| frame.pts_us <= clock_us.saturating_add(EARLY_SLACK_US))
            {
                // Select and upload without starting the audio callback yet.
                paused = self.user_pause;
            } else if ready || expired {
                // A stream with a positive start offset needs a running clock
                // before its first frame can become due.
                if expired && !ready {
                    tracing::warn!(
                        target: "video",
                        timeout_s = GATE_TIMEOUT.as_secs(),
                        "видео: первый кадр не готов за таймаут — часы пущены принудительно"
                    );
                }
                self.gate = None;
                // Нарочитая пауза пользователя не расталкивается.
                if !self.user_pause {
                    clock.set_paused(false);
                    tracing::debug!(target: "video", "часы пущены (гейт старта снят: первый кадр готов)");
                }
                paused = clock.is_paused();
            }
        }

        // An ordinary seek preserves its requested clock even between frames.
        // Stepping instead adopts the adjacent decoded PTS while paused.
        if let Some(step) = self.pending_step {
            // Дренаж конвейера без LOOKAHEAD-границ: очереди конечны
            // (обратное давление демультиплексора); устаревшие поколения — дроп.
            while let Ok(msg) = frame_rx.try_recv() {
                match msg {
                    FrameMsg::Frame(f) if f.serial == cur_serial => {
                        // Only the last frame before the target and the first
                        // at/after it are needed, even for long GOPs.
                        if f.pts_us <= step.boundary() {
                            self.queue.clear();
                        }
                        let reached = f.pts_us >= step.boundary();
                        self.queue.push_back(f);
                        if reached {
                            break;
                        }
                    }
                    FrameMsg::Eof(generation) if generation == cur_serial => break,
                    _ => self.dropped += 1,
                }
            }
            let have_target = self.queue.iter().any(|f| f.pts_us >= step.boundary());
            if have_target || (self.is_ended() && frame_rx.is_empty()) {
                if let Some(i) = step.candidate(self.queue.iter().map(|f| f.pts_us)) {
                    self.dropped += i as u64;
                    self.queue.drain(0..i);
                    if let Some(f) = self.queue.pop_front() {
                        let pts = f.pts_us;
                        let upload = tracing::enabled!(target: "koma_frame", tracing::Level::TRACE)
                            .then(Instant::now);
                        match self.display(gpu, f) {
                            Ok(()) => {
                                upload_us = upload.map(|start| start.elapsed().as_micros() as u64);
                                self.last_shown_pts = self.current.as_ref().map(|c| c.frame.pts_us);
                                if paused && !matches!(step, StepRequest::Seek(_)) {
                                    self.step_resume = Some(pts);
                                    clock.set_position_us(pts);
                                    tracing::info!(target: "video", pts_us = pts, serial = cur_serial, "frame step");
                                }
                                tracing::debug!(
                                    target: "video",
                                    pts_us = pts,
                                    target_us = step.boundary(),
                                    at_end = !have_target,
                                    "видео: покадровый шаг"
                                );
                            }
                            Err(err) => {
                                tracing::error!(target: "video", error = %err, "шаг: загрузка кадра не удалась")
                            }
                        }
                    }
                }
                self.pending_step = None;
            }
        }

        // A redraw can arrive between timer ticks (especially on video-only input).
        if !paused && self.pending_step.is_none() {
            self.advance_wall();
            let clock_us = clock.position_us();
            if let Some(idx) = due_index(self.queue.iter().map(|f| f.pts_us), clock_us) {
                for old in self.queue.drain(0..idx) {
                    self.dropped += 1;
                    self.late_replacements += 1;
                    tracing::trace!(target: "koma_frame", serial = old.serial, pts_us = old.pts_us, clock_us, "late replacement");
                    if self.dropped.is_multiple_of(DROP_LOG_EVERY) {
                        tracing::debug!(
                            target: "video",
                            total_drops = self.dropped,
                            late_by_us = clock_us.saturating_sub(old.pts_us),
                            "видео: кадр отброшен (отставание от звука)"
                        );
                    }
                }
                // Показать голову очереди. Кадр старее уже показанного
                // (регрессия pts в очереди — «отмотка») не показывается.
                if let Some(f) = self.queue.pop_front() {
                    if self.last_shown_pts.is_some_and(|prev| f.pts_us < prev) {
                        self.dropped += 1;
                        tracing::warn!(
                            target: "video",
                            prev_pts_us = self.last_shown_pts.unwrap_or_default(),
                            pts_us = f.pts_us,
                            "видео: кадр с регрессией pts отброшен (защита от отмотки)"
                        );
                    } else {
                        let upload = tracing::enabled!(target: "koma_frame", tracing::Level::TRACE)
                            .then(Instant::now);
                        match self.display(gpu, f) {
                            Ok(()) => {
                                upload_us = upload.map(|start| start.elapsed().as_micros() as u64);
                                self.last_shown_pts = self.current.as_ref().map(|c| c.frame.pts_us);
                            }
                            Err(err) => {
                                tracing::error!(target: "video", error = %err, "загрузка кадра в GPU не удалась");
                            }
                        }
                    }
                }
            }
        }

        // ---- Рендер ----
        let Some(cur) = self.current.as_ref() else {
            drop(guard);
            return Ok(false);
        };

        let rendered_serial = cur.frame.serial;
        let pts_us = cur.frame.pts_us;

        // ---- Геометрия правок (снимок значений: «До/После» — без правок) ----
        let edits = if self.compare {
            VideoEdits::default()
        } else {
            self.edits.clone()
        };
        let meta_deg = self.source.as_ref().map_or(0.0, |s| s.info.rotation_deg);
        let sar = self
            .source
            .as_ref()
            .map_or(1.0, |s| if s.info.sar > 0.0 { s.info.sar } else { 1.0 });
        let q = combined_quarters(meta_deg, edits.quarter_turns);
        // SAFETY: чтение полей валидного кадра (размер для dest-прямоугольника).
        let (frame_w, frame_h) = unsafe {
            let f = &*cur.frame.frame.as_ptr();
            (f.width.max(0) as f32, f.height.max(0) as f32)
        };
        let frame_crop = edits.frame_crop(frame_w as u32, frame_h as u32);
        let dest = self.viewport_dest(
            (frame_w, frame_h),
            frame_crop,
            sar,
            q,
            edits.aspect,
            (vp_w as f32, vp_h as f32),
        );
        let color_active = !self.compare && edits.color != ColorAdjustment::default();

        // Параметры рендера (пресет качества + тумблеры + хуки; указатель
        // hooks копируется — user_hooks не меняются на время отрисовки).
        let params = self.build_params();
        let mut image = unsafe { Self::build_image_frame(cur, q, frame_crop.as_ref())? };
        reflect_source(&mut image.crop, q, edits.flip_h, edits.flip_v);

        // Place upright subtitles on the visible video area. Use the same
        // destination as the image even when a zoom extends beyond the FBO.
        let (x, y, w, h) = dest;
        let left = x.max(0.);
        let top = y.max(0.);
        let width = ((x + w).min(vp_w as f32) - left).round().clamp(1., 4095.) as i32;
        let height = ((y + h).min(vp_h as f32 * self.caption_limit) - top)
            .round()
            .clamp(1., 4095.) as i32;
        if let Some(subs) = &mut self.subs {
            subs.engine.set_frame_size(width, height);
        }
        self.update_subtitles(gpu, clock.position_us(), left, top)?;
        let result = if color_active {
            // Цветокоррекция активна: кадр без субтитров -> RT, uniform-пассы,
            // субтитры поверх, копия на экран (draw_color_pipeline).
            unsafe {
                self.draw_color_pipeline(
                    gl,
                    ctx.renderer,
                    gpu,
                    image,
                    params,
                    vp_w,
                    vp_h,
                    fbo,
                    dest,
                    &edits.color,
                )
            }
        } else {
            // Прямой путь: одна отрисовка кадра с оверлеями субтитров.
            let (ovl_ptr, ovl_num) = self
                .subs
                .as_ref()
                .and_then(|s| s.overlays.as_ref())
                .map_or((core::ptr::null(), 0), |o| {
                    (o.overlays.as_ptr(), o.overlays.len() as c_int)
                });
            // SAFETY: gpu/renderer валидны, GL current (guard выше).
            unsafe {
                Self::draw_plain(
                    ctx.renderer,
                    gpu,
                    &image,
                    params,
                    vp_w,
                    vp_h,
                    fbo,
                    dest,
                    self.icc,
                    ovl_ptr,
                    ovl_num,
                )
            }
        };

        result?;
        self.last_viewport = Some((vp_w as f32, vp_h as f32));
        // Both rendering paths have finished (including libass), Slint has
        // not drawn its captions, controls, dialogs or other overlays yet.
        if let Some(shot) = shot
            && rendered_serial == cur_serial
            && self
                .source
                .as_ref()
                .is_some_and(|s| s.serial.load(Ordering::Acquire) == cur_serial)
        {
            tracing::debug!(target:"video", pts_us, serial=cur_serial, vp_w, vp_h, "display PNG readback");
            shot.read(&guard, cur_serial);
        }
        if !self.first_displayed {
            self.first_displayed = true;
            tracing::info!(target: "video", pts_us, elapsed_ms = crate::prof::elapsed_ms(), "видео: первый кадр показан");
        }
        tracing::trace!(target: "koma_frame", pts_us, clock_us = clock.position_us(), dropped = self.dropped,
            serial = cur_serial, queue = self.queue.len(), pending = frame_rx.len(),
            upload_us, render_us = t_render.elapsed().as_micros() as u64,
            elapsed_us = crate::prof::elapsed_us(), "video underlay");
        self.rendered += 1;
        self.maybe_capture(&guard);

        // ---- Телеметрия конвейера (каждый N-й кадр, уровень debug) ----
        // Интервалы BeforeRendering, отставание головы очереди от часов и
        // суммарные дропы — по ним читаются фризы/дёрганья в логах.
        if self.rendered.is_multiple_of(RENDER_LOG_EVERY) {
            let interval_us = self
                .last_render
                .map_or(0, |t| t.elapsed().as_micros() as u64);
            let clock_us = clock.position_us();
            let head_pts_us = self.queue.front().map(|f| f.pts_us);
            tracing::debug!(
                target: "video",
                rendered = self.rendered,
                dropped = self.dropped,
                queue = self.queue.len(),
                clock_us,
                head_pts_us = ?head_pts_us,
                ahead_us = head_pts_us.map_or(0, |p| p.saturating_sub(clock_us)),
                interval_us,
                "видео: телеметрия рендера"
            );
        }
        // Длительность самой отрисовки (перед render() -> здесь): >25 мс
        // значит, что BeforeRendering съедает кадровые интервалы. Значение
        // запоминается: оно объясняет паузу до следующего `render` в логе
        // «сбой отрисовки».
        self.last_render_us = t_render.elapsed().as_micros() as u64;
        let render_ms = self.last_render_us / 1000;
        if render_ms > SLOW_RENDER_MS {
            tracing::warn!(
                target: "video",
                render_ms,
                rendered = self.rendered,
                "видео: отрисовка затянулась"
            );
        }
        self.last_render = Some(Instant::now());

        drop(guard);
        Ok(true)
    }

    /// Загрузить кадр в GPU (планы -> `pl_tex`) с переиспользованием
    /// текстур: пересоздание только при смене формата/размера, иначе
    /// данные загружаются в существующие текстуры (`pl_upload_plane`
    /// загружает в переданный непустой `pl_tex`). Порядок GL-потока
    /// гарантирует: предыдущая отрисовка, читавшая текстуру, выполнена
    /// до новой загрузки.
    fn display(&mut self, gpu: placebo::pl_gpu, frame: VideoFrame) -> anyhow::Result<()> {
        let pixfmt_i = {
            // SAFETY: чтение поля валидного кадра.
            unsafe { (*frame.frame.as_ptr()).format }
        };
        let Some(layout) = pixfmt_from_int(pixfmt_i) else {
            anyhow::bail!("неподдержанный пиксельный формат ({pixfmt_i})");
        };
        // Фактический формат показанного кадра — для панели «ⓘ».
        self.shown_pix_fmt = {
            // SAFETY: av_get_pix_fmt_name возвращает статическую строку или null.
            let name = unsafe { av::av_get_pix_fmt_name(layout) };
            if name.is_null() {
                None
            } else {
                Some(
                    unsafe { core::ffi::CStr::from_ptr(name) }
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        };
        let Some(spec) = layout_for(layout) else {
            anyhow::bail!(
                "пиксельный формат {pixfmt_i} не поддержан (список: yuv420/422/444, nv12/21, p010, gbrp, rgb24)"
            );
        };

        // SAFETY: чтение полей валидного кадра.
        let (width, height) = unsafe {
            let f = &*frame.frame.as_ptr();
            (f.width.max(0) as u32, f.height.max(0) as u32)
        };

        // Once uploads start, a failed plane must not expose a mix of frames.
        self.current = None;
        // Смена геометрии: пересоздать кэш текстур.
        let key = (pixfmt_i, width, height);
        let cache_ready = self.tex_key == Some(key) && self.tex_cache.len() == spec.planes.len();
        if !cache_ready {
            self.destroy_frame_texs(gpu);
            self.tex_key = Some(key);
            self.tex_cache
                .resize_with(spec.planes.len(), core::ptr::null);
        }

        let mut planes: [placebo::pl_plane; 4] = unsafe { zeroed() };
        // SAFETY: the incoming frame owns the metadata and plane buffers.
        let f = unsafe { &*frame.frame.as_ptr() };
        let (sx, sy) = chroma_offset(f.chroma_location);
        for (i, spec) in spec.planes.iter().enumerate() {
            let (pw, ph) = spec.dimensions(width, height);
            let stride = f.linesize[i];
            let row_stride = stride.unsigned_abs() as usize;
            anyhow::ensure!(
                pw > 0
                    && ph > 0
                    && !f.data[i].is_null()
                    && row_stride >= pw as usize * spec.pixel_stride,
                "неверные размеры или шаг плана {i}"
            );
            // With negative linesize, AVFrame points at the last physical row.
            let data = if stride < 0 {
                // SAFETY: move within this frame's plane to the lowest address.
                unsafe { f.data[i].offset((ph - 1) as isize * stride as isize) }
            } else {
                f.data[i]
            };

            let data = placebo::pl_plane_data {
                type_: placebo::pl_fmt_type_PL_FMT_UNORM,
                width: pw as c_int,
                height: ph as c_int,
                component_size: spec.sizes,
                component_pad: [0, 0, 0, 0],
                component_map: spec.map,
                pixel_stride: spec.pixel_stride,
                row_stride,
                pixels: data as *const c_void,
                ..unsafe { zeroed() }
            };
            let plane = &mut planes[i];
            // SAFETY: data ссылается на валидную память плана кадра; кадр
            // живёт до конца загрузки (очередь держит AVFrame); tex — наш
            // кэш (NULL при пересоздании — тогда libplacebo создаст новый).
            let ok = unsafe { placebo::pl_upload_plane(gpu, plane, &mut self.tex_cache[i], &data) };
            if !ok || self.tex_cache[i].is_null() {
                // Кэш недействителен (несовместимые параметры): сбросить,
                // следующий кадр пересоздаст текстуры.
                self.destroy_frame_texs(gpu);
                anyhow::bail!("pl_upload_plane плана {i} не удался (см. лог libplacebo)");
            }
            // pl_upload_plane determines the component mapping. Preserve it and
            // verify that the sampled UNORM precision matches the bit encoding.
            let fmt = unsafe { &*(*self.tex_cache[i]).params.format };
            anyhow::ensure!(
                fmt.type_ == placebo::pl_fmt_type_PL_FMT_UNORM
                    && fmt.component_depth[..spec.components]
                        .iter()
                        .all(|&b| b == spec.sizes[0]),
                "неверная глубина текстуры плана {i}"
            );
            plane.flipped = stride < 0;
            plane.shift_x = if spec.w_shift > 0 { sx } else { 0.0 };
            plane.shift_y = if spec.h_shift > 0 { sy } else { 0.0 };
        }

        if !self.first_displayed {
            crate::prof::mark_once("video: first upload complete");
        }
        self.current = Some(Current {
            frame,
            planes,
            num_planes: spec.planes.len() as c_int,
            bits: spec.bits,
        });
        Ok(())
    }

    /// Обновление субтитрового слоя: дренаж событий, синхронизация режима,
    /// рендер libass и упаковка битмапов в атлас-оверлеи.
    fn update_subtitles(
        &mut self,
        gpu: placebo::pl_gpu,
        clock_us: u64,
        dx: f32,
        dy: f32,
    ) -> anyhow::Result<()> {
        let Some(subs) = &mut self.subs else {
            return Ok(());
        };

        // Синхронизация режима с глобальными настройками.
        subs.engine.set_mode(settings::global().sub_mode());
        let mode = subs.engine.mode();
        while let Ok(ev) = subs.events.try_recv() {
            if self
                .source
                .as_ref()
                .is_some_and(|src| ev.serial == src.serial.load(Ordering::Acquire))
            {
                subs.engine.feed_event(ev.line);
            }
        }

        let delay = self
            .source
            .as_ref()
            .map_or(0, |src| src.subtitle_delay_ms.load(Ordering::Relaxed));
        let Some(clock_us) = subtitle_time(clock_us, delay) else {
            subs.plain_text = None;
            self.drop_sub_overlays(gpu);
            return Ok(());
        };
        match mode {
            SubMode::Off => {
                subs.plain_text = None;
                self.drop_sub_overlays(gpu);
            }
            SubMode::PlainText => {
                // Рендер libass не вызывается: чистый текст — в Slint UI.
                subs.plain_text = subs.engine.plain_text(clock_us);
                self.drop_sub_overlays(gpu);
            }
            SubMode::FullAss | SubMode::SimplifiedAss => {
                subs.plain_text = None;
                let rendered = subs.engine.render(clock_us);
                match rendered {
                    Some(bitmaps) => self.build_sub_overlays(gpu, &bitmaps, dx, dy)?,
                    None => self.drop_sub_overlays(gpu),
                }
            }
        }
        Ok(())
    }

    /// Освободить атлас-текстуру субтитров.
    fn drop_sub_overlays(&mut self, gpu: placebo::pl_gpu) {
        if let Some(subs) = &mut self.subs
            && let Some(overlays) = subs.overlays.take()
        {
            let mut atlas = overlays.atlas;
            // SAFETY: единственная обёртка атласа.
            unsafe { placebo::pl_tex_destroy(gpu, &mut atlas) };
        }
    }

    /// Упаковать битмапы libass в R8-атлас и собрать массив `pl_overlay`
    /// (по одному на битмап, координаты — в пикселях окна через масштаб
    /// dest-прямоугольника).
    fn build_sub_overlays(
        &mut self,
        gpu: placebo::pl_gpu,
        bitmaps: &[SubBitmap],
        dx: f32,
        dy: f32,
    ) -> anyhow::Result<()> {
        if bitmaps.is_empty() {
            self.drop_sub_overlays(gpu);
            return Ok(());
        }

        // ---- Геометрия атласа: полочная упаковка ----
        // Площадь с 1px запасом (защита от билинейного «протекания» соседей).
        let total: u64 = bitmaps
            .iter()
            .map(|b| u64::from(b.w + 1) * u64::from(b.h + 1))
            .sum();
        let mut atlas_w = ((total as f64).sqrt().ceil() as i32)
            // +1 на зазор упаковки: битмап ширины W занимает W+1 колонку.
            .max(bitmaps.iter().map(|b| b.w as i32 + 1).max().unwrap_or(2))
            .clamp(64, ATLAS_MAX);
        let mut atlas_h = atlas_w;
        let fit = |bitmaps: &[SubBitmap], w: i32, h: i32| -> Option<Vec<(i32, i32)>> {
            let mut positions = Vec::with_capacity(bitmaps.len());
            let (mut x, mut y, mut shelf) = (0, 0, 0);
            for b in bitmaps {
                let (bw, bh) = (b.w as i32 + 1, b.h as i32 + 1);
                if bw > w {
                    return None; // битмап шире атласа
                }
                if x + bw > w {
                    x = 0;
                    y += shelf;
                    shelf = 0;
                }
                if y + bh > h {
                    return None; // не влезло — расширяем атлас
                }
                positions.push((x, y));
                x += bw;
                shelf = shelf.max(bh);
            }
            Some(positions)
        };
        let mut positions = fit(bitmaps, atlas_w, atlas_h);
        // Расширяем: если есть битмап шире атласа — ширину, иначе высоту
        // (блюр/тени дают крупные битмапы).
        let widest = bitmaps.iter().map(|b| b.w as i32 + 1).max().unwrap_or(2);
        while positions.is_none() && (atlas_w < ATLAS_MAX || atlas_h < ATLAS_MAX) {
            if atlas_h < ATLAS_MAX && widest <= atlas_w {
                atlas_h = (atlas_h * 2).min(ATLAS_MAX);
            } else if atlas_w < ATLAS_MAX {
                atlas_w = (atlas_w * 2).min(ATLAS_MAX);
            } else if atlas_h < ATLAS_MAX {
                atlas_h = (atlas_h * 2).min(ATLAS_MAX);
            } else {
                break;
            }
            positions = fit(bitmaps, atlas_w, atlas_h);
        }
        let Some(positions) = positions else {
            tracing::warn!(target: "video", "атлас субтитров переполнен — часть битмапов пропущена");
            // Плотно прижаться к максимуму: сверх лимита не влезают только
            // самые крупные битмапы — попробовать с меньшим числом.
            return self.build_sub_overlays(gpu, &bitmaps[..bitmaps.len() / 2], dx, dy);
        };

        let Some(subs) = self.subs.as_mut() else {
            return Ok(());
        };

        // ---- Заполнение буфера альфы ----
        let buf_len = (atlas_w as usize) * (atlas_h as usize);
        subs.atlas_buf.clear();
        subs.atlas_buf.resize(buf_len, 0);
        for (b, (x, y)) in bitmaps.iter().zip(&positions) {
            let (bw, bh, stride) = (b.w as usize, b.h as usize, b.stride as usize);
            let base = (*y as usize) * (atlas_w as usize) + (*x as usize);
            for row in 0..bh {
                let dst = base + row * (atlas_w as usize);
                let src = row * stride;
                let len = if row + 1 == bh { bw } else { stride };
                // Последняя строка может быть короче страйда.
                let len = len.min(b.data.len().saturating_sub(src));
                if len > 0 && dst + len <= buf_len {
                    subs.atlas_buf[dst..dst + len].copy_from_slice(&b.data[src..src + len]);
                }
            }
        }

        // ---- Текстура атласа (пересоздание только при смене размера) ----
        let resize_needed = subs
            .overlays
            .as_ref()
            .is_none_or(|o| o.atlas_w != atlas_w || o.atlas_h != atlas_h);
        if resize_needed {
            if let Some(old) = subs.overlays.take() {
                let mut atlas = old.atlas;
                // SAFETY: единственная обёртка атласа.
                unsafe { placebo::pl_tex_destroy(gpu, &mut atlas) };
            }
            // SAFETY: gpu валиден; формат R8 (стандартный UNORM-формат).
            let fmt = unsafe { placebo::pl_find_named_fmt(gpu, c"r8".as_ptr()) };
            anyhow::ensure!(!fmt.is_null(), "R8-формат недоступен на этом GPU");
            // SAFETY: параметры корректны; единственный владелец.
            let atlas = unsafe {
                placebo::pl_tex_create(
                    gpu,
                    &placebo::pl_tex_params {
                        w: atlas_w,
                        h: atlas_h,
                        d: 0,
                        format: fmt,
                        sampleable: true,
                        host_writable: true,
                        ..zeroed()
                    },
                )
            };
            anyhow::ensure!(
                !atlas.is_null(),
                "создание атласа субтитров ({atlas_w}x{atlas_h}) не удалось"
            );
            subs.overlays = Some(SubOverlays {
                atlas,
                parts: Vec::new(),
                overlays: Vec::new(),
                atlas_w,
                atlas_h,
            });
        }
        let overlays = subs.overlays.as_mut().expect("атлас создан выше");
        overlays.parts.clear();
        overlays.overlays.clear();
        overlays.atlas_w = atlas_w;
        overlays.atlas_h = atlas_h;

        // SAFETY: загрузка атласа в текстуру (ptr ссылается на буфер размера
        // W*H, row_pitch = W).
        let ok = unsafe {
            placebo::pl_tex_upload(
                gpu,
                &placebo::pl_tex_transfer_params {
                    tex: overlays.atlas,
                    row_pitch: atlas_w as usize,
                    ptr: subs.atlas_buf.as_mut_ptr().cast::<c_void>(),
                    ..zeroed()
                },
            )
        };
        anyhow::ensure!(ok, "pl_tex_upload атласа не удался");

        for (b, (x, y)) in bitmaps.iter().zip(&positions) {
            if b.w == 0 || b.h == 0 {
                continue;
            }
            let [r, g, bl, a] = crate::media::subtitles::ass_color_to_rgba(b.color);
            // src — фрагмент атласа; dst — позиция битмапа в кадре (b.x/b.y
            // от libass) относительно видимой области видео.
            overlays.parts.push(placebo::pl_overlay_part {
                src: placebo::pl_rect2df {
                    x0: *x as f32,
                    y0: *y as f32,
                    x1: (*x + b.w as i32) as f32,
                    y1: (*y + b.h as i32) as f32,
                },
                dst: placebo::pl_rect2df {
                    x0: dx + b.x as f32,
                    y0: dy + b.y as f32,
                    x1: dx + b.x as f32 + b.w as f32,
                    y1: dy + b.y as f32 + b.h as f32,
                },
                color: [r, g, bl, a],
            });
        }
        // Оверлеи собираются после заполнения parts: указатели на элементы
        // parts должны быть стабильны на время pl_render_image.
        for part in &overlays.parts {
            overlays.overlays.push(placebo::pl_overlay {
                tex: overlays.atlas,
                mode: placebo::pl_overlay_mode_PL_OVERLAY_MONOCHROME,
                coords: placebo::pl_overlay_coords_PL_OVERLAY_COORDS_DST_FRAME,
                repr: placebo::pl_color_repr {
                    sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                    levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                    // ВАЖНО: именно INDEPENDENT (straight). Цвета из libass —
                    // прямые RGBA; в renderer.c mono-путь при INDEPENDENT
                    // делает color.a *= tex.r и блендит SRC_ALPHA, при
                    // PREMULTIPLIED — color.rgba *= tex.r и blend ONE (наш
                    // не-premultiplied цвет дал бы тёмные ореолы).
                    alpha: placebo::pl_alpha_mode_PL_ALPHA_INDEPENDENT,
                    ..unsafe { zeroed() }
                },
                color: placebo::pl_color_space {
                    primaries: placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
                    transfer: placebo::pl_color_transfer_PL_COLOR_TRC_SRGB,
                    ..unsafe { zeroed() }
                },
                parts: part,
                num_parts: 1,
            });
        }
        Ok(())
    }

    /// Сборка `pl_frame` источника (планы, колорметрия, HDR, поворот, кроп).
    /// Полностью самодостаточен по значениям (планы — копии tex-хэндлов
    /// кэша), поэтому не удерживает заём `self` при дальнейших `&mut self`
    /// вызовах пайплайна цветокоррекции.
    ///
    /// # Safety
    /// Кадр валиден (жив в `self.current`), `tex_cache` заполнен `display`.
    unsafe fn build_image_frame(
        cur: &Current,
        quarters: u8,
        frame_crop: Option<&FrameRect>,
    ) -> anyhow::Result<placebo::pl_frame> {
        // SAFETY: кадр валиден (жив в `self.current`).
        let f = unsafe { &*cur.frame.frame.as_ptr() };
        let pixfmt_i = f.format;
        let pixfmt = pixfmt_from_int(pixfmt_i)
            .ok_or_else(|| anyhow::anyhow!("неверный пиксельный формат {pixfmt_i}"))?;
        let (width, height) = (f.width.max(0) as u32, f.height.max(0) as u32);

        // ---- Колорметрия + HDR ----
        let mut hdr: placebo::pl_hdr_metadata = unsafe { zeroed() };
        // SAFETY: кадр валиден.
        unsafe { map_hdr_metadata(cur.frame.frame.as_ptr(), &mut hdr) };

        // Кроп источника: пиксели исходного (неповернутого) кадра. Флипы
        // реализуются «отражённым» кропом (libplacebo: «This rect may be
        // flipped»).
        let crop = frame_crop.map_or(
            placebo::pl_rect2df {
                x0: 0.0,
                y0: 0.0,
                x1: width as f32,
                y1: height as f32,
            },
            |c| placebo::pl_rect2df {
                x0: c.x0,
                y0: c.y0,
                x1: c.x1,
                y1: c.y1,
            },
        );

        Ok(placebo::pl_frame {
            num_planes: cur.num_planes,
            planes: cur.planes,
            repr: placebo::pl_color_repr {
                bits: cur.bits,
                sys: color_system(source_matrix(f, pixfmt)),
                levels: if full_range(f, pixfmt) {
                    placebo::pl_color_levels_PL_COLOR_LEVELS_FULL
                } else {
                    placebo::pl_color_levels_PL_COLOR_LEVELS_LIMITED
                },
                alpha: placebo::pl_alpha_mode_PL_ALPHA_UNKNOWN,
                ..unsafe { zeroed() }
            },
            color: placebo::pl_color_space {
                primaries: color_primaries(f.color_primaries),
                transfer: color_transfer(f.color_trc),
                hdr,
            },
            crop,
            rotation: rotation_for(quarters),
            ..unsafe { zeroed() }
        })
    }

    /// Целевой фрейм: SDR-дисплей (sRGB), dest-прямоугольник, оверлеи
    /// субтитров (передаются значением — указатель на стабильный массив
    /// `SubOverlays::overlays`).
    #[allow(clippy::too_many_arguments)]
    fn build_target(
        target_tex: placebo::pl_tex,
        _vp_w: i32,
        _vp_h: i32,
        dest: (f32, f32, f32, f32),
        icc: Option<placebo::pl_icc_object>,
        overlays_ptr: *const placebo::pl_overlay,
        overlays_num: c_int,
    ) -> placebo::pl_frame {
        let (dx, dy, dw, dh) = dest;
        placebo::pl_frame {
            num_planes: 1,
            planes: [
                placebo::pl_plane {
                    texture: target_tex,
                    // GL-фреймбуфер: origin снизу-слева => цель «перевёрнута».
                    flipped: true,
                    components: 4,
                    component_mapping: [0, 1, 2, 3],
                    address_mode: placebo::pl_tex_address_mode_PL_TEX_ADDRESS_CLAMP,
                    shift_x: 0.0,
                    shift_y: 0.0,
                },
                unsafe { zeroed() },
                unsafe { zeroed() },
                unsafe { zeroed() },
            ],
            repr: placebo::pl_color_repr {
                sys: placebo::pl_color_system_PL_COLOR_SYSTEM_RGB,
                levels: placebo::pl_color_levels_PL_COLOR_LEVELS_FULL,
                alpha: placebo::pl_alpha_mode_PL_ALPHA_PREMULTIPLIED,
                ..unsafe { zeroed() }
            },
            color: placebo::pl_color_space {
                primaries: placebo::pl_color_primaries_PL_COLOR_PRIM_BT_709,
                transfer: placebo::pl_color_transfer_PL_COLOR_TRC_SRGB,
                // HDR-метаданные цели пустые: libplacebo тон-мапит HDR ->
                // SDR автоматически по разнице source/target.
                hdr: unsafe { zeroed() },
            },
            // ICC-профиль монитора (если загружен в настройках).
            icc: icc.unwrap_or_else(core::ptr::null),
            crop: placebo::pl_rect2df {
                x0: dx,
                y0: dy,
                x1: dx + dw,
                y1: dy + dh,
            },
            rotation: 0,
            // Субтитровый слой libass (может быть пуст — Off/PlainText).
            overlays: overlays_ptr,
            num_overlays: overlays_num,
            ..unsafe { zeroed() }
        }
    }

    /// Параметры рендера: пресет качества + тумблеры + пользовательские
    /// шейдеры (указатели копируются — список стабилен на время вызова).
    fn build_params(&self) -> placebo::pl_render_params {
        let mut params: placebo::pl_render_params = match settings::global().quality() {
            Quality::Fast => unsafe { core::ptr::read(std::ptr::addr_of!(pl_render_fast_params)) },
            Quality::Default => unsafe {
                core::ptr::read(std::ptr::addr_of!(pl_render_default_params))
            },
            Quality::High => unsafe {
                core::ptr::read(std::ptr::addr_of!(pl_render_high_quality_params))
            },
        };
        if !settings::global().deband() {
            params.deband_params = core::ptr::null_mut();
        }
        if !settings::global().dither() {
            params.dither_params = core::ptr::null_mut();
        }
        // Пользовательские шейдеры (.glsl/.hook через pl_mpv_user_shader_parse).
        if !self.user_hooks.is_empty() {
            params.hooks = self.user_hooks.as_ptr();
            params.num_hooks = self.user_hooks.len() as c_int;
        }
        params
    }

    /// Прямой путь: одна отрисовка кадра с оверлеями субтитров в текущий
    /// FBO (прежнее поведение — без цветокоррекции).
    ///
    /// # Safety
    /// GL-контекст current, `gpu`/`renderer` валидны, текстуры загружены,
    /// `overlays_ptr` живёт до конца вызова.
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_plain(
        renderer: placebo::pl_renderer,
        gpu: placebo::pl_gpu,
        image: &placebo::pl_frame,
        params: placebo::pl_render_params,
        vp_w: i32,
        vp_h: i32,
        fbo: i32,
        dest: (f32, f32, f32, f32),
        icc: Option<placebo::pl_icc_object>,
        overlays_ptr: *const placebo::pl_overlay,
        overlays_num: c_int,
    ) -> anyhow::Result<()> {
        // Целевой фрейм: обёртка текущего FBO (см. ImagePass).
        // SAFETY: gpu валиден, параметры корректны.
        let target_tex: placebo::pl_tex = unsafe {
            placebo::pl_opengl_wrap(
                gpu,
                &placebo::pl_opengl_wrap_params {
                    texture: 0,
                    framebuffer: fbo.max(0) as c_uint,
                    width: vp_w,
                    height: vp_h,
                    depth: 0,
                    target: 0,
                    iformat: GL_RGBA8,
                },
            )
        };
        anyhow::ensure!(
            !target_tex.is_null(),
            "pl_opengl_wrap(fbo={fbo}, {vp_w}x{vp_h}) вернул NULL"
        );
        let target = Self::build_target(
            target_tex,
            vp_w,
            vp_h,
            dest,
            icc,
            overlays_ptr,
            overlays_num,
        );
        // Проверяем возвращаемый bool! Подробности ошибки напишет libplacebo
        // через C-колбэк pl_log_params -> tracing.
        let ok = unsafe { placebo::pl_render_image(renderer, image, &target, &params) };
        // Обёрнутую target-текстуру уничтожаем после каждого кадра.
        let mut t = target_tex;
        // SAFETY: единственная обёртка этой текстуры.
        unsafe { placebo::pl_tex_destroy(gpu, &mut t) };
        anyhow::ensure!(ok, "pl_render_image вернул false (см. лог libplacebo выше)");
        Ok(())
    }

    /// Отрисовка с активной цветокоррекцией: кадр БЕЗ субтитров -> rt_a,
    /// [резкость rt_a -> rt_b], цвет-пасс -> другой RT (scissor по dest —
    /// letterbox не окрашивается), субтитры поверх готового кадра отдельным
    /// вызовом (`skip_target_clearing`), копия результата на экран.
    /// Все параметры — `glUniform` (перекомпиляции при драге нет).
    ///
    /// # Safety
    /// GL-контекст current, `gpu`/`renderer` валидны, текстуры загружены.
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_color_pipeline(
        &mut self,
        gl: &glow::Context,
        renderer: placebo::pl_renderer,
        gpu: placebo::pl_gpu,
        image: placebo::pl_frame,
        params: placebo::pl_render_params,
        vp_w: i32,
        vp_h: i32,
        screen_fbo: i32,
        dest: (f32, f32, f32, f32),
        color: &ColorAdjustment,
    ) -> anyhow::Result<()> {
        // Ленивая инициализация программ/таргетов под окно.
        // SAFETY: контекст current (BeforeRendering).
        unsafe {
            if let Err(err) = self.color_gfx.ensure(gl, vp_w, vp_h) {
                self.color_gfx.destroy(gl);
                tracing::warn!(target: "video", error = %err, "цвет-пасс: инициализация не удалась — кадр без коррекции");
                // Откат на прямой путь (кадр с субтитрами, без коррекции).
                let (ovl_ptr, ovl_num) = self
                    .subs
                    .as_ref()
                    .and_then(|s| s.overlays.as_ref())
                    .map_or((core::ptr::null(), 0), |o| {
                        (o.overlays.as_ptr(), o.overlays.len() as c_int)
                    });
                return Self::draw_plain(
                    renderer, gpu, &image, params, vp_w, vp_h, screen_fbo, dest, self.icc, ovl_ptr,
                    ovl_num,
                );
            }
        }

        // ---- 1. Кадр (без субтитров) -> rt_a ----
        let (rt_a_tex, rt_a_fbo) = {
            let rt = self.color_gfx.rt_a.as_ref().expect("ensure создал rt_a");
            (rt.tex.get(), rt.fbo.get())
        };
        // SAFETY: gpu валиден; обёртка уничтожается ниже.
        let rt_tex_wrap = unsafe {
            placebo::pl_opengl_wrap(
                gpu,
                &placebo::pl_opengl_wrap_params {
                    texture: rt_a_tex,
                    framebuffer: rt_a_fbo,
                    width: vp_w,
                    height: vp_h,
                    depth: 0,
                    target: 0,
                    iformat: GL_RGBA8,
                },
            )
        };
        anyhow::ensure!(!rt_tex_wrap.is_null(), "пл_opengl_wrap(rt_a) вернул NULL");
        let target = Self::build_target(
            rt_tex_wrap,
            vp_w,
            vp_h,
            dest,
            self.icc,
            core::ptr::null(),
            0,
        );
        // SAFETY: renderer/gpu валидны; GL current.
        let ok = unsafe { placebo::pl_render_image(renderer, &image, &target, &params) };
        let mut w = rt_tex_wrap;
        // SAFETY: единственная обёртка rt_a.
        unsafe { placebo::pl_tex_destroy(gpu, &mut w) };
        anyhow::ensure!(ok, "pl_render_image(rt_a) вернул false");

        // ---- 2. GL-проходы (резкость + цвет) ----
        // scissor по dest-прямоугольнику: коррекция не окрашивает letterbox
        // (при Fill-аспекте клампится в окно).
        let (dx, dy, dw, dh) = dest;
        let sc_x = (dx.floor().max(0.0)) as i32;
        let sc_y = ((vp_h as f32 - dy - dh).floor().max(0.0)) as i32;
        let sc_w = (dw.ceil().min(vp_w as f32 - sc_x as f32).max(0.0)) as i32;
        let sc_h = (dh.ceil().min(vp_h as f32 - sc_y as f32).max(0.0)) as i32;
        let sharpen = color.sharpen.clamp(0.0, 2.0);
        let gfx = &mut self.color_gfx;
        // SAFETY: контекст current; программы/RT созданы ensure.
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            if sharpen > 0.001 {
                // Pre-пасс резкости: rt_a -> rt_b (u_sharpen = 0 — копия).
                gl.bind_framebuffer(
                    glow::DRAW_FRAMEBUFFER,
                    Some(glow::NativeFramebuffer(
                        gfx.rt_b.as_ref().expect("rt_b").fbo,
                    )),
                );
                gl.viewport(0, 0, vp_w, vp_h);
                gl.enable(glow::SCISSOR_TEST);
                gl.scissor(sc_x, sc_y, sc_w, sc_h);
                let prog = gfx.sharpen.expect("программа резкости");
                gl.use_program(Some(prog));
                if let Some(loc) = &gfx.u_sharp_size {
                    gl.uniform_2_f32(Some(loc), vp_w as f32, vp_h as f32);
                }
                if let Some(loc) = &gfx.u_sharp_amt {
                    gl.uniform_1_f32(Some(loc), sharpen);
                }
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(
                    glow::TEXTURE_2D,
                    Some(glow::NativeTexture(gfx.rt_a.as_ref().expect("rt_a").tex)),
                );
                gfx.draw_quad(gl);
            }
            // Цвет-пасс: источник (rt_b при резкости, иначе rt_a) -> другой RT.
            let src_tex = if sharpen > 0.001 {
                gfx.rt_b.as_ref().expect("rt_b").tex
            } else {
                gfx.rt_a.as_ref().expect("rt_a").tex
            };
            let dst_rt = if sharpen > 0.001 {
                gfx.rt_a.as_ref().expect("rt_a")
            } else {
                gfx.rt_b.as_ref().expect("rt_b")
            };
            gl.bind_framebuffer(
                glow::DRAW_FRAMEBUFFER,
                Some(glow::NativeFramebuffer(dst_rt.fbo)),
            );
            gl.viewport(0, 0, vp_w, vp_h);
            gl.disable(glow::SCISSOR_TEST);
            let prog = gfx.color.expect("программа цвета");
            gl.use_program(Some(prog));
            gl.uniform_4_f32(
                gfx.u_color[0].as_ref(),
                dx + dw * 0.5,
                vp_h as f32 - dy - dh * 0.5,
                dw * 0.5,
                dh * 0.5,
            );
            let values: [f32; COLOR_UNIS - 1] = [
                color.exposure,
                color.brightness,
                color.contrast,
                color.saturation,
                color.gamma,
                color.temperature,
                color.tint,
                color.shadows,
                color.highlights,
                color.vignette,
                color.filter,
            ];
            for (loc, value) in gfx.u_color[1..].iter().zip(values) {
                gl.uniform_1_f32(loc.as_ref(), value);
            }
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(glow::NativeTexture(src_tex)));
            gfx.draw_quad(gl);
            gl.disable(glow::SCISSOR_TEST);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        let final_tex = if sharpen > 0.001 {
            self.color_gfx.rt_a.as_ref().expect("rt_a").tex
        } else {
            self.color_gfx.rt_b.as_ref().expect("rt_b").tex
        };
        let final_fbo = if sharpen > 0.001 {
            self.color_gfx.rt_a.as_ref().expect("rt_a").fbo
        } else {
            self.color_gfx.rt_b.as_ref().expect("rt_b").fbo
        };

        // ---- 3. Субтитры поверх готового кадра (только оверлеи) ----
        let overlays = self.subs.as_ref().and_then(|s| s.overlays.as_ref());
        if let Some(ovl) = overlays {
            // SAFETY: gpu валиден; обёртка уничтожается ниже.
            let ov_tex_wrap = unsafe {
                placebo::pl_opengl_wrap(
                    gpu,
                    &placebo::pl_opengl_wrap_params {
                        texture: final_tex.get(),
                        framebuffer: final_fbo.get(),
                        width: vp_w,
                        height: vp_h,
                        depth: 0,
                        target: 0,
                        iformat: GL_RGBA8,
                    },
                )
            };
            if !ov_tex_wrap.is_null() {
                let target = Self::build_target(
                    ov_tex_wrap,
                    vp_w,
                    vp_h,
                    dest,
                    None,
                    ovl.overlays.as_ptr(),
                    ovl.overlays.len() as c_int,
                );
                // skip_target_clearing в params: draw_empty_overlays не
                // перерисовывает фон (готовый кадр цвет-пасса сохраняется).
                let mut ov_params = params;
                ov_params.skip_target_clearing = true;
                // SAFETY: renderer валиден; GL current; оверлеи живы.
                unsafe {
                    let ok =
                        placebo::pl_render_image(renderer, core::ptr::null(), &target, &ov_params);
                    let mut w = ov_tex_wrap;
                    placebo::pl_tex_destroy(gpu, &mut w);
                    if !ok {
                        tracing::warn!(target: "video", "субтитры поверх цвет-пасса не отрисовались");
                    }
                }
            }
        }

        // ---- 4. Копия результата на экран ----
        // SAFETY: контекст current; состояние восстанавливает GlStateGuard.
        unsafe {
            // FBO 0 — дефолтный фреймбуфер (None в glow): на композиторах
            // без offscreen-сцены текущий FBO именно нулевой.
            let screen = u32::try_from(screen_fbo.max(0))
                .ok()
                .and_then(NonZeroU32::new);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, screen.map(glow::NativeFramebuffer));
            gl.viewport(0, 0, vp_w, vp_h);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            let prog = self.color_gfx.copy.expect("программа копии");
            gl.use_program(Some(prog));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(glow::NativeTexture(final_tex)));
            self.color_gfx.draw_quad(gl);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        Ok(())
    }

    /// Разобрать пользовательские шейдеры (только при доступном gpu; тексты
    /// уже прочитаны рабочим потоком). Вызывается из `render`.
    fn update_user_shaders(&mut self, gpu: placebo::pl_gpu) {
        let Some(sources) = settings::global().take_dirty_shaders() else {
            return;
        };
        // Новая порция источников: переразобрать весь список (старые хуки
        // освобождаем — они созданы в этом gpu).
        for hook in self.user_hooks.drain(..) {
            // SAFETY: хук разобран pl_mpv_user_shader_parse в этом gpu.
            unsafe { placebo::pl_mpv_user_shader_destroy(&mut { hook }) };
        }
        for src in sources {
            // SAFETY: gpu валиден; src.data живёт на время вызова
            // (libplacebo копирует разобранное в структуру хука).
            let hook = unsafe {
                placebo::pl_mpv_user_shader_parse(
                    gpu,
                    src.data.as_ptr().cast::<c_char>(),
                    src.data.len(),
                )
            };
            if hook.is_null() {
                tracing::warn!(target: "video", shader = %src.name, "шейдер не разобран libplacebo");
            } else {
                tracing::info!(target: "video", shader = %src.name, "шейдер подключён");
                self.user_hooks.push(hook);
            }
        }
    }

    /// Разобрать (или снять) ICC-профиль монитора. Требует `pl_log` контекста.
    fn update_icc(&mut self, log: placebo::pl_log) {
        let Some(update) = settings::global().take_dirty_icc() else {
            return;
        };
        let close = |old: Option<placebo::pl_icc_object>| {
            if let Some(old) = old {
                let mut old: placebo::pl_icc_object = old;
                // SAFETY: единственная ссылка на объект ICC.
                unsafe { placebo::pl_icc_close(&mut old) };
            }
        };
        let Some((path, bytes)) = update else {
            close(self.icc.take());
            return;
        };
        // SAFETY: log валиден; bytes живёт на время вызова (объект держит
        // свою копию профиля), hash — произвольная сигнатура кеша.
        let obj = unsafe {
            placebo::pl_icc_open(
                log,
                &placebo::pl_icc_profile {
                    data: bytes.as_ptr().cast::<c_void>(),
                    len: bytes.len(),
                    signature: {
                        // FNV-1a: стабильная сигнатура содержимого профиля.
                        let mut h: u64 = 0xcbf29ce484222325;
                        for &b in &bytes {
                            h ^= u64::from(b);
                            h = h.wrapping_mul(0x100000001b3);
                        }
                        h
                    },
                },
                core::ptr::null(),
            )
        };
        if obj.is_null() {
            tracing::warn!(target: "video", path = %path.display(), "ICC-профиль не открыт");
        } else {
            tracing::info!(target: "video", path = %path.display(), "ICC-профиль применён");
            close(self.icc.replace(obj));
        }
    }
}

impl Default for VideoPass {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VideoPass {
    fn drop(&mut self) {
        self.destroy_tex();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_view_is_independent_and_suspends_without_losing_zoom() {
        let mut pass = VideoPass::new();
        let base = (160.0, 90.0);
        let dims = (320.0, 180.0);
        let dest = |p: &VideoPass| p.viewport_dest(base, None, 1.0, 0, AspectMode::Auto, dims);
        let original = dest(&pass);
        pass.set_viewport_percent(200);
        assert_eq!(pass.viewport_percent(), 200);
        assert_ne!(dest(&pass), original);
        assert!(pass.edits.is_neutral());
        pass.set_viewport_suspended(true);
        assert_eq!(dest(&pass), original);
        pass.adjust_viewport(2, 0, 0);
        assert_eq!(pass.viewport_percent(), 200);
        pass.set_viewport_suspended(false);
        assert_ne!(dest(&pass), original);
        pass.set_compare(true);
        assert_eq!(pass.viewport_percent(), 200);
        pass.clear();
        assert_eq!(pass.viewport_percent(), 100);
        assert_eq!(dest(&pass), original);
    }

    #[test]
    fn minimap_key_accepts_only_same_session_seek_and_geometry() {
        let key = MinimapKey {
            session: Arc::new(AtomicU64::new(1)),
            serial: 1,
            pts_us: 0,
            width: 640,
            height: 480,
            sar: 1.0,
            quarters: 0,
            flip_h: false,
            flip_v: false,
            crop: None,
            aspect: AspectMode::Auto,
        };
        let mut newer = key.clone();
        newer.pts_us = 100;
        assert_ne!(key, newer);
        assert!(key.same_context(&newer));
        newer.serial = 2;
        assert!(!key.same_context(&newer));
        newer = key.clone();
        newer.session = Arc::new(AtomicU64::new(1));
        assert!(!key.same_context(&newer));
        newer = key.clone();
        newer.flip_h = true;
        assert!(!key.same_context(&newer));
        newer = key.clone();
        newer.crop = Some(CropRect::new(0.1, 0.1, 0.9, 0.9));
        assert!(!key.same_context(&newer));
    }

    #[test]
    fn high_rate_playing_media_gets_polling_headroom() {
        for (fps, speed) in [
            (24.0, 1.0),
            (60.0, 1.0),
            (75.0, 1.0),
            (120.0, 0.5),
            (0.0, 1.0),
            (f64::NAN, 1.0),
            (f64::INFINITY, 1.0),
            (120.0, f32::NAN),
        ] {
            assert_eq!(video_poll_interval(fps, speed, true), VIDEO_TICK);
        }
        for (fps, speed) in [(90.0, 1.0), (119.88, 1.0), (120.0, 1.0), (60.0, 2.0)] {
            assert_eq!(
                video_poll_interval(fps, speed, true),
                Duration::from_millis(4)
            );
            assert_eq!(video_poll_interval(fps, speed, false), VIDEO_TICK);
        }
    }

    #[test]
    fn vfr_step_uses_adjacent_decoded_timestamps() {
        let pts = [0, 17_000, 18_000, 207_000, 240_000, 700_000];
        for (index, anchor) in pts.into_iter().enumerate() {
            for (step, expected) in [
                (StepRequest::Previous(anchor), index.saturating_sub(1)),
                (StepRequest::Next(anchor), (index + 1).min(pts.len() - 1)),
            ] {
                assert_eq!(step.candidate(pts.into_iter()), Some(expected));
            }
        }
        assert_eq!(
            StepRequest::Seek(200_000).candidate(pts.into_iter()),
            Some(2)
        );
        assert_eq!(StepRequest::Next(0).candidate([].into_iter()), None);
    }

    #[test]
    fn stepping_skips_duplicate_timestamps_in_both_directions() {
        let pts = [0, 10_000, 10_000, 100_000];
        assert_eq!(
            StepRequest::Next(10_000).candidate(pts.into_iter()),
            Some(3)
        );
        assert_eq!(
            StepRequest::Previous(10_000).candidate(pts.into_iter()),
            Some(0)
        );
    }

    #[test]
    fn diagnostics_reset_per_source_without_resetting_capture_index() {
        let mut pass = VideoPass::new();
        pass.rendered = 21;
        pass.late_replacements = 3;
        pass.clear();
        assert_eq!(pass.rendered, 21);
        assert_eq!(pass.source_start_draw, 21);
        assert_eq!(pass.late_replacements, 0);
        assert!(pass.diagnostics(false).is_empty());
    }

    #[test]
    fn audio_deadline_smooths_buffer_steps_and_stops_at_underrun() {
        let clock = AudioClock::new();
        let mut last = None;
        let start = Instant::now();
        let mut sample =
            |ms| AudioDeadline::sample(&mut last, &clock, start + Duration::from_millis(ms));
        assert_eq!(sample(0), 0);
        for ms in (8_u64..=80).step_by(8) {
            clock.set_position_us(ms.div_ceil(10) * 10_000);
            assert_eq!(sample(ms), ms * 1_000);
        }
        assert_eq!(sample(120), 80_000);
        clock.invalidate(500_000);
        assert_eq!(sample(128), 500_000);
        clock.set_speed(2.0);
        clock.set_position_us(520_000);
        assert_eq!(sample(136), 520_000);
        clock.set_position_us(540_000);
        assert_eq!(sample(144), 540_000);
        clock.set_position_us(580_000);
        assert_eq!(sample(152), 580_000);
        clock.invalidate(0);
        assert_eq!(sample(160), 0);
    }

    #[test]
    fn quantized_audio_clock_keeps_both_due_frames() {
        let pts = [1_133_000, 1_150_000];
        assert_eq!(due_index(pts.into_iter(), 1_130_000), None);
        assert_eq!(due_index(pts.into_iter(), 1_150_000), Some(0));
        assert_eq!(due_index(pts.into_iter(), 1_154_000), Some(1));
    }

    #[test]
    fn stall_skips_only_late_frames_with_due_replacements() {
        let pts = [0, 17_000, 33_000, 50_000, 320_000];
        assert_eq!(due_index(pts.into_iter(), 53_000), Some(2));
        assert_eq!(due_index(pts.into_iter(), 310_000), Some(3));
        assert_eq!(due_index(pts.into_iter(), 319_000), Some(4));
        assert_eq!(due_index(std::iter::empty(), 200), None);
        assert_eq!(due_index([u64::MAX].into_iter(), u64::MAX), Some(0));
    }

    #[test]
    fn pending_display_save_cannot_cross_seek_or_source_change() {
        let mut pass = VideoPass::new();
        for seek in [true, false] {
            let (sender, receiver) = crossbeam_channel::bounded(1);
            pass.display_shot = Some(DisplayRequest {
                requested: Instant::now(),
                serial: 1,
                sender,
            });
            if seek {
                pass.on_seek();
            } else {
                pass.clear();
            }
            assert!(matches!(
                receiver.try_recv(),
                Err(crossbeam_channel::TryRecvError::Disconnected)
            ));
        }
    }

    #[test]
    fn shot_ppm_is_top_down_rgb() {
        let rgba = [1, 2, 3, 0, 4, 5, 6, 255, 7, 8, 9, 64, 10, 11, 12, 128];
        let mut ppm = Vec::new();
        write_ppm(&mut ppm, 2, 2, &rgba).expect("PPM");
        let payload = ppm.strip_prefix(b"P6\n2 2\n255\n").expect("PPM header");
        assert_eq!(payload, [7, 8, 9, 10, 11, 12, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn snapshot_crop_uses_current_frame_dimensions() {
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mut frame = ffi::AvFrame::new();
        // SAFETY: выделяем буферы кадра для av_frame_ref. GPU в тесте нет.
        unsafe {
            let f = &mut *frame.as_mut_ptr();
            f.width = 32;
            f.height = 16;
            f.format = av::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
            assert_eq!(av::av_frame_get_buffer(f, 32), 0);
        }
        let mut pass = VideoPass::new();
        pass.current = Some(Current {
            frame: VideoFrame {
                frame,
                pts_us: 0,
                serial: 0,
                pool_slot: None,
            },
            planes: unsafe { zeroed() },
            num_planes: 0,
            bits: unsafe { zeroed() },
        });
        pass.edits.crop = Some(crate::video_tools::CropRect::new(0.25, 0.25, 0.75, 0.75));
        let crop = pass
            .snapshot_capture(false)
            .expect("capture")
            .crop
            .expect("crop");
        assert_eq!((crop.x0, crop.y0, crop.x1, crop.y1), (8.0, 4.0, 24.0, 12.0));
        pass.edits.quarter_turns = 1;
        pass.edits.flip_h = true;
        pass.edits.color.brightness = 0.3;
        let source = pass.snapshot_capture(true).expect("source");
        let adjusted = pass.snapshot_capture(false).expect("adjusted");
        pass.clear();
        // SAFETY: the capture owns a reference independent of the renderer.
        let frame = unsafe { &*source.frame.as_ptr() };
        assert_eq!((frame.width, frame.height), (32, 16));
        assert!(source.crop.is_none());
        assert_eq!(source.quarters, 0);
        assert!(!source.flip_h && !source.flip_v);
        assert_eq!(source.color, ColorAdjustment::default());
        assert!(adjusted.flip_h && adjusted.crop.is_some());
        assert_eq!(adjusted.quarters, 1);
        assert_eq!(adjusted.color.brightness, 0.3);
    }

    #[test]
    fn display_reflection_uses_encoded_axes() {
        let mut rect = placebo::pl_rect2df {
            x0: 0.0,
            y0: 20.0,
            x1: 100.0,
            y1: 80.0,
        };
        reflect_source(&mut rect, 1, true, false);
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (0.0, 80.0, 100.0, 20.0)
        );
        reflect_source(&mut rect, 0, true, true);
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (100.0, 20.0, 0.0, 80.0)
        );
    }

    #[test]
    fn rotation_maps_degrees_to_quarter_turns() {
        assert_eq!(
            i64::from(rotation_of(0.0)),
            i64::from(placebo::PL_ROTATION_0)
        );
        assert_eq!(
            i64::from(rotation_of(-90.0)),
            i64::from(placebo::PL_ROTATION_270)
        );
        assert_eq!(
            i64::from(rotation_of(90.0)),
            i64::from(placebo::PL_ROTATION_90)
        );
        assert_eq!(
            i64::from(rotation_of(180.0)),
            i64::from(placebo::PL_ROTATION_180)
        );
        assert_eq!(
            i64::from(rotation_of(270.0)),
            i64::from(placebo::PL_ROTATION_270)
        );
        assert_eq!(
            i64::from(rotation_of(360.0)),
            i64::from(placebo::PL_ROTATION_0)
        );
        // Итоговая ориентация из четвертей — та же конвенция.
        assert_eq!(
            i64::from(rotation_for(0)),
            i64::from(placebo::PL_ROTATION_0)
        );
        assert_eq!(
            i64::from(rotation_for(1)),
            i64::from(placebo::PL_ROTATION_90)
        );
        assert_eq!(
            i64::from(rotation_for(3)),
            i64::from(placebo::PL_ROTATION_270)
        );
    }

    #[test]
    fn hdr_transfers_and_mastering_luminance() {
        use av::AVColorTransferCharacteristic as T;
        assert_eq!(
            color_transfer(T::AVCOL_TRC_SMPTE2084),
            placebo::pl_color_transfer_PL_COLOR_TRC_PQ
        );
        assert_eq!(
            color_transfer(T::AVCOL_TRC_ARIB_STD_B67),
            placebo::pl_color_transfer_PL_COLOR_TRC_HLG
        );
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().unwrap();
        let mut frame = ffi::AvFrame::new();
        // SAFETY: av_frame_new_side_data owns a zeroed, aligned allocation for this frame.
        unsafe {
            let side = av::av_frame_new_side_data(
                frame.as_mut_ptr(),
                av::AVFrameSideDataType::AV_FRAME_DATA_MASTERING_DISPLAY_METADATA,
                core::mem::size_of::<AvMasteringDisplayMetadata>() as _,
            );
            assert!(!side.is_null());
            let md = (*side).data.cast::<AvMasteringDisplayMetadata>();
            md.write(zeroed());
            (*md).has_luminance = 1;
            (*md).min_luminance = av::AVRational { num: 1, den: 200 };
            (*md).max_luminance = av::AVRational { num: 1000, den: 1 };
            let mut hdr = zeroed();
            map_hdr_metadata(frame.as_ptr(), &mut hdr);
            assert_eq!(hdr.min_luma, 0.005);
            assert_eq!(hdr.max_luma, 1000.0);
        }
    }

    #[test]
    fn ten_bit_samples_normalize_equally() {
        use av::AVPixelFormat as P;
        for (fmt, shift) in [(P::AV_PIX_FMT_YUV420P10LE, 0), (P::AV_PIX_FMT_P010LE, 6)] {
            let layout = layout_for(fmt).expect("10-bit layout");
            assert_eq!(layout.bits.sample_depth, 16);
            assert_eq!(layout.bits.color_depth, 10);
            assert_eq!(layout.bits.bit_shift, shift);
            assert_eq!(layout.planes[1].dimensions(5, 3), (3, 2));
            let mut repr = placebo::pl_color_repr {
                sys: placebo::pl_color_system_PL_COLOR_SYSTEM_BT_709,
                levels: placebo::pl_color_levels_PL_COLOR_LEVELS_LIMITED,
                bits: layout.bits,
                ..unsafe { zeroed() }
            };
            // SAFETY: libplacebo only mutates the local POD representation.
            let scale = unsafe { placebo::pl_color_repr_normalize(&mut repr) };
            for code in [64, 512, 940] {
                assert_eq!((code << shift) as f32 * scale, (code * 64) as f32);
            }
        }
    }

    #[test]
    fn interleaved_and_rgb_plane_layouts() {
        use av::AVPixelFormat as P;
        for (fmt, stride, sizes, map) in [
            (P::AV_PIX_FMT_NV12, 2, [8, 8, 0, 0], [1, 2, 0, 0]),
            (P::AV_PIX_FMT_NV21, 2, [8, 8, 0, 0], [2, 1, 0, 0]),
            (P::AV_PIX_FMT_P010LE, 4, [16, 16, 0, 0], [1, 2, 0, 0]),
            (P::AV_PIX_FMT_P016LE, 4, [16, 16, 0, 0], [1, 2, 0, 0]),
            (P::AV_PIX_FMT_RGB24, 3, [8, 8, 8, 0], [0, 1, 2, 0]),
            (P::AV_PIX_FMT_BGR24, 3, [8, 8, 8, 0], [2, 1, 0, 0]),
        ] {
            let layout = layout_for(fmt).expect("pixel layout");
            let p = layout.planes.last().expect("packed plane");
            assert_eq!((p.pixel_stride, p.sizes, p.map), (stride, sizes, map));
        }
        let gbr = layout_for(P::AV_PIX_FMT_GBRP10LE).expect("planar RGB");
        for (p, channel) in gbr.planes.iter().zip([1, 2, 0]) {
            assert_eq!((p.pixel_stride, p.sizes[0], p.map[0]), (2, 16, channel));
        }
    }

    #[test]
    fn untagged_frames_and_chroma_siting() {
        use av::{AVChromaLocation as L, AVColorSpace as S, AVPixelFormat as P};
        crate::media::ffmpeg_lazy::FfmpegRuntime::get().expect("FFmpeg");
        let mut frame = ffi::AvFrame::new();
        // SAFETY: unique, live AVFrame with FFmpeg's unspecified defaults.
        let f = unsafe { &mut *frame.as_mut_ptr() };
        f.width = 720;
        f.height = 576;
        assert_eq!(source_matrix(f, P::AV_PIX_FMT_NV12), S::AVCOL_SPC_BT470BG);
        f.width = 1280;
        assert_eq!(source_matrix(f, P::AV_PIX_FMT_NV12), S::AVCOL_SPC_BT709);
        assert!(!full_range(f, P::AV_PIX_FMT_NV12));
        assert!(full_range(f, P::AV_PIX_FMT_YUVJ420P));
        assert!(full_range(f, P::AV_PIX_FMT_RGB24));
        assert_eq!(chroma_offset(L::AVCHROMA_LOC_LEFT), (-0.5, 0.0));
        assert_eq!(chroma_offset(L::AVCHROMA_LOC_CENTER), (0.0, 0.0));
        assert_eq!(chroma_offset(L::AVCHROMA_LOC_TOPLEFT), (-0.5, -0.5));
    }

    #[test]
    fn layout_covers_h264_hevc_av1_formats() {
        // Форматы типичных H.264/HEVC/AV1-видео должны быть поддержаны.
        let required = [
            av::AVPixelFormat::AV_PIX_FMT_YUV420P,
            av::AVPixelFormat::AV_PIX_FMT_YUVJ420P,
            av::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
            av::AVPixelFormat::AV_PIX_FMT_YUV444P,
            av::AVPixelFormat::AV_PIX_FMT_NV12,
            av::AVPixelFormat::AV_PIX_FMT_P010LE,
            av::AVPixelFormat::AV_PIX_FMT_GBRP,
            av::AVPixelFormat::AV_PIX_FMT_RGB24,
        ];
        for p in required {
            assert!(layout_for(p).is_some(), "формат {p:?} не поддержан");
        }
        // Раскладка YUV420P: 3 плана, хрома — полразмера.
        let l = layout_for(av::AVPixelFormat::AV_PIX_FMT_YUV420P).unwrap();
        assert_eq!(l.planes.len(), 3);
        assert_eq!((l.planes[1].w_shift, l.planes[1].h_shift), (1, 1));
        assert_eq!(l.planes[1].map[0], 1, "план 1 — Cb (канал 1)");
        assert_eq!(l.planes[2].map[0], 2, "план 2 — Cr (канал 2)");
        // NV12: 2 плана, второй — interleaved CbCr.
        let l = layout_for(av::AVPixelFormat::AV_PIX_FMT_NV12).unwrap();
        assert_eq!(l.planes.len(), 2);
        assert_eq!(l.planes[1].components, 2);
        assert_eq!(l.planes[1].pixel_stride, 2);
    }
}
