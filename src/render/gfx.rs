//! Простейшая GL-инфраструктура для «дорогого» фона и стеклянных панелей
//! (GPU-блюр, которого нет у Slint - реализация требований BeforeRendering).
//!
//! Содержит:
//! - [`GlassGfx`] - фуллскрин-квад + шейдеры: копия, Kawase-блюр (1/4 разрешения,
//!   2 прохода), композит с лёгким saturate, процедурная шахматка;
//! - FBO-таргеты: сцена (полное разрешение) и пинг-понг 1/4 (блюр).
//!
//! Шейдеры пишутся сразу под GLSL ES 3.0 / GL 3.3 core (синтаксис `in/out`
//! совпадает, различается только строка `#version`). Всё выполняется внутри
//! `RenderingState::BeforeRendering`; состояние контекста вокруг вызовов
//! восстанавливает `GlStateGuard` вызывающей стороны (AGENT.md, инвариант 1).

use core::num::NonZeroU32;

use glow::HasContext;

/// Целевой фреймбуфер для рендера пасса (экран или промежуточная сцена).
/// Сырые GL-хэндлы: `image_pass` передаёт их в `pl_opengl_wrap_params`.
#[derive(Debug, Clone, Copy)]
pub struct RenderTarget {
    /// GL-текстура, прикреплённая к FBO (0 - экранный backbuffer).
    pub texture: u32,
    /// GL-фреймбуфер.
    pub fbo: u32,
    /// Размеры, физические пиксели.
    pub w: i32,
    pub h: i32,
}

/// Прямоугольник стеклянной панели: физические пиксели, y вниз от верха окна.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlassRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub radius: f32,
}

/// FBO + RGBA8-текстура.
struct Rt {
    tex: NonZeroU32,
    fbo: NonZeroU32,
    w: i32,
    h: i32,
}

impl Rt {
    fn target(&self) -> RenderTarget {
        RenderTarget {
            texture: self.tex.get(),
            fbo: self.fbo.get(),
            w: self.w,
            h: self.h,
        }
    }
}

/// Скомпилированная программа + локации uniform'ов (сэмплер всегда в
/// TEXTURE0 - юнит по умолчанию, явная установка не требуется).
struct Prog {
    program: glow::NativeProgram,
    u_halfpixel: Option<glow::NativeUniformLocation>,
    u_sat: Option<glow::NativeUniformLocation>,
    u_cell: Option<glow::NativeUniformLocation>,
    u_rect: Option<glow::NativeUniformLocation>,
    u_radius: Option<glow::NativeUniformLocation>,
}

/// Квад + программы + таргеты. Всё создаётся лениво в первом кадре,
/// пересоздаётся при смене размеров окна, уничтожается в `destroy`.
pub struct GlassGfx {
    is_es: Option<bool>,
    vao: Option<glow::NativeVertexArray>,
    vbo: Option<glow::NativeBuffer>,
    copy: Option<Prog>,
    kawase: Option<Prog>,
    checker: Option<Prog>,
    composite: Option<Prog>,
    transform: Option<ColorProg>,
    scene: Option<Rt>,
    /// Отдельный таргет для тайлов при активном пассе трансформации:
    /// прозрачный фон, premultiplied - пасс анпремультиплицирует и смешивает
    /// поверх фона scene (поворот не вращает фон, углы остаются фоном).
    image_rt: Option<Rt>,
    /// Копия слоя после pre-пасса резкости (вход геометрического пасса).
    blit_rt: Option<Rt>,
    /// Виньетка: RGBA16F-текстура 512×512 с запечённым на CPU множителем
    /// (RGB = vig, может быть > 1 для светлой виньетки) + кэш ключа
    /// (vignette, aspect). Программа - `ColorProg::vig`.
    vig_tex: Option<glow::NativeTexture>,
    vig_cache: (u32, u32),
    blur_a: Option<Rt>,
    blur_b: Option<Rt>,
}

/// Вершинный шейдер: фуллскрин-квад, uv = pos*0.5+0.5.
const VS: &str = r#"
in vec2 a_pos;
out vec2 v_uv;
void main() {
    v_uv = a_pos * 0.5 + 0.5;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;

/// Копия/даунскейл сэмплом (билинейная фильтрация текстуры).
const FS_COPY: &str = r#"
uniform sampler2D u_tex;
in vec2 v_uv;
out vec4 o_color;
void main() { o_color = vec4(texture(u_tex, v_uv).rgb, 1.0); }
"#;

/// Один проход Kawase-блюра: 5 выборок с крестовым смещением halfpixel.
const FS_KAWASE: &str = r#"
uniform sampler2D u_tex;
uniform vec2 u_halfpixel;
in vec2 v_uv;
out vec4 o_color;
void main() {
    vec4 sum = texture(u_tex, v_uv) * 4.0;
    sum += texture(u_tex, v_uv - u_halfpixel);
    sum += texture(u_tex, v_uv + u_halfpixel);
    sum += texture(u_tex, v_uv + vec2(u_halfpixel.x, -u_halfpixel.y));
    sum += texture(u_tex, v_uv - vec2(u_halfpixel.x, -u_halfpixel.y));
    o_color = sum / 8.0;
}
"#;

/// Процедурная шахматка (физические пиксели, ячейка `u_cell`).
const FS_CHECKER: &str = r#"
uniform float u_cell;
out vec4 o_color;
void main() {
    float k = mod(floor(gl_FragCoord.x / u_cell) + floor(gl_FragCoord.y / u_cell), 2.0);
    vec3 c = mix(vec3(0.157, 0.157, 0.180), vec3(0.243, 0.243, 0.283), k);
    o_color = vec4(c, 1.0);
}
"#;

/// Композит размытого слоя с затемнением (×0.60), подъёмом насыщенности и SDF-маской скругления:
/// под стеклянными панелями тёмная тонировка Slint суммируется с затемнённым
/// блюром - текст читаем даже поверх снега/неба/песка.
const FS_COMPOSITE: &str = r#"
uniform sampler2D u_tex;
uniform float u_sat;
uniform vec4 u_rect;    // (cx, cy, half_w, half_h) в окне (GL px, y вверх)
uniform float u_radius; // радиус скругления, px
in vec2 v_uv;
out vec4 o_color;
void main() {
    vec2 p = abs(gl_FragCoord.xy - u_rect.xy);
    float r = clamp(u_radius, 0.0, min(u_rect.z, u_rect.w));
    vec2 q = p - u_rect.zw + vec2(r);
    float dist = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
    float alpha = smoothstep(0.75, -0.75, dist);
    if (alpha <= 0.0) {
        discard;
    }
    vec3 c = texture(u_tex, v_uv).rgb;
    float luma = dot(c, vec3(0.2126, 0.7152, 0.0722));
    o_color = vec4(mix(vec3(luma), c, u_sat) * 0.60, alpha);
}
"#;

/// Вершинный шейдер виньеточного overlay-квада: прямоугольник задаётся
/// NDC-uniform'ом (вся геометрия считается на CPU - в фрагментном шейдере
/// только одна выборка, см. комментарий к FS_SHARPEN про драйвер NVIDIA).
const VS_VIG: &str = r#"
uniform vec4 u_ndc; // x0, y0, x1, y1 в NDC
in vec2 a_pos;
out vec2 v_uv;
void main() {
    vec2 t = a_pos * 0.5 + 0.5;
    v_uv = t;
    gl_Position = vec4(mix(u_ndc.xy, u_ndc.zw, t), 0.0, 1.0);
}
"#;

/// Программа пасса трансформации: локации uniform'ов запрашиваются один раз
/// при компиляции (перекомпиляции при движении ползунков нет - только
/// glUniform).
struct ColorProg {
    program: glow::NativeProgram,
    u: Vec<Option<glow::NativeUniformLocation>>,
    /// Pre-пасс резкости (image_rt → blit_rt) и его uniform'ы.
    sharpen: glow::NativeProgram,
    u_sharp: Vec<Option<glow::NativeUniformLocation>>,
    /// Виньеточный квад (VS_VIG + FS_COPY) и локация NDC-прямоугольника.
    vig: glow::NativeProgram,
    u_ndc: Option<glow::NativeUniformLocation>,
}

/// Имена uniform'ов pre-пасса резкости.
const SHARPEN_UNIS: [&str; 3] = ["u_tex", "u_size", "u_sharpen"];

/// Имена uniform'ов единого пасса трансформации (индексы = порядок записи).
const GEO_UNIS: [&str; 14] = [
    "u_tex",
    "u_size",
    "u_center",
    "u_mat",
    "u_exposure",
    "u_brightness",
    "u_contrast",
    "u_saturation",
    "u_gamma",
    "u_shadows",
    "u_highlights",
    "u_temperature",
    "u_tint",
    "u_filter",
];

impl ColorProg {
    /// Локация по индексу в GEO_UNIS.
    fn geo(&self, i: usize) -> Option<&glow::NativeUniformLocation> {
        self.u.get(i).and_then(|l| l.as_ref())
    }

    /// Локация по индексу в SHARPEN_UNIS.
    fn sharp(&self, i: usize) -> Option<&glow::NativeUniformLocation> {
        self.u_sharp.get(i).and_then(|l| l.as_ref())
    }
}

/// Параметры пасса трансформации (заполняет image_pass.rs каждый кадр).
/// Геометрия - физические пиксели окна, y вниз от верха (как в UI);
/// в шейдер переводится в GL-координаты (y вверх) в apply_transform.
#[derive(Debug, Clone, Copy, Default)]
pub struct TransformUniforms {
    // Точечная коррекция (формулы = ColorAdjustment::transform_rgb).
    pub exposure: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub shadows: f32,
    pub highlights: f32,
    pub temperature: f32,
    pub tint: f32,
    /// Резкость: 0..2 (0 - нейтрально; Unsharp Mask 3×3).
    pub sharpen: f32,
    pub filter: f32,
    // Произвольный поворот (0° - тождественная матрица в шейдере).
    pub straighten_deg: f32,
    /// Зум автообрезки (>= 1; 1 - без масштабирования).
    pub zoom: f32,
    // Геометрия: размер окна и центр отображаемой области.
    pub win_h: f32,
    /// Центр отображаемой области (пиксели окна, y вниз).
    pub center_x: f32,
    pub center_y: f32,
}

/// Pre-пасс резкости: image_rt → blit_rt, Unsharp Mask 3×3
/// (`u_sharpen` = 0 - тождество). Формула = `sharpen_pixels`
/// (src/render/image_edit.rs). Специально отдельный минимальный шейдер:
/// девять выборок в одном шейдере с геометрией/цветом провоцировали
/// ошибку компиляции NVIDIA (мусор вне центральной области кадра).
const FS_SHARPEN: &str = r#"
uniform sampler2D u_tex;
uniform vec2 u_size;
uniform float u_sharpen;
in vec2 v_uv;
out vec4 o_color;

void main() {
    vec2 t = 1.0 / u_size;
    vec4 s = texture(u_tex, v_uv);
    vec3 c = s.rgb / max(s.a, 0.0039);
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

/// Пасс трансформации: поворот/зум + маска границ + точечная цветокоррекция.
/// Один фрагментный шейдер, все параметры uniform'ы (glUniform1f/2f/4f):
/// ползунки двигаются мгновенно, БЕЗ перекомпиляции. Формулы точь-в-точь
/// повторяют CPU-экспорт (`ColorAdjustment::transform_rgb` в
/// src/render/image_edit.rs) - предпросмотр и файл идентичны.
/// Источник - слой тайлов с premultiplied-альфой (прозрачный фон):
/// RGB анпремультиплицируются; пустые углы поворота прозрачны.
/// Конструкция безветвенная и без texelFetch/множественных выборок: на
/// части драйверов NVIDIA такое сочетание с геометрией компилируется
/// неверно (мусор вне центральной области кадра), поэтому резкость
/// вынесена в FS_SHARPEN, а виньетка - в overlay-квад (draw_vignette).
const FS_GEO: &str = r#"
uniform sampler2D u_tex;
uniform vec2 u_size;     // размер окна, px
uniform vec2 u_center;   // центр поворота, GL px (y вверх)
uniform vec4 u_mat;      // (cos, sin, -sin, cos) / zoom; 0° - тождество
uniform float u_exposure;
uniform float u_brightness;
uniform float u_contrast;
uniform float u_saturation;
uniform float u_gamma;
uniform float u_shadows;
uniform float u_highlights;
uniform float u_temperature;
uniform float u_tint;
uniform float u_filter;
in vec2 v_uv;
out vec4 o_color;

const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

vec3 xform(vec3 c, float vign) {
    c *= exp2(u_exposure);
    c = u_contrast * c + u_brightness;
    float luma = dot(c, LUMA);
    c = mix(vec3(luma), c, u_saturation);
    float msh = 1.0 - clamp(luma, 0.0, 1.0);
    float mhi = clamp(luma, 0.0, 1.0);
    c *= 1.0 + 0.75 * u_shadows * msh * msh;
    c *= 1.0 + 0.75 * u_highlights * mhi * mhi;
    c.r *= 1.0 + 0.25 * u_temperature;
    c.b *= 1.0 - 0.25 * u_temperature;
    c.g *= 1.0 - 0.25 * u_tint;
    c = pow(max(c, vec3(0.0)), vec3(1.0 / u_gamma));
    vec3 sep = vec3(
        dot(c, vec3(0.393, 0.769, 0.189)),
        dot(c, vec3(0.349, 0.686, 0.168)),
        dot(c, vec3(0.272, 0.534, 0.131)));
    c = mix(c, sep, u_filter);
    c *= vign;
    return clamp(c, 0.0, 1.0);
}

void main() {
    vec2 d0 = v_uv * u_size - u_center;
    vec2 d = vec2(u_mat.x * d0.x + u_mat.z * d0.y,
                  u_mat.y * d0.x + u_mat.w * d0.y);
    vec2 px = u_center + d;
    vec2 ok = step(vec2(0.0), px) * step(px, u_size - vec2(0.5));
    vec4 s = texture(u_tex, px / u_size);
    float a = s.a;
    vec3 c = s.rgb / max(a, 0.0039);
    c = xform(c, 1.0);
    o_color = vec4(c, a * ok.x * ok.y);
}
"#;

impl Default for GlassGfx {
    fn default() -> Self {
        Self::new()
    }
}

impl GlassGfx {
    pub fn new() -> Self {
        Self {
            is_es: None,
            vao: None,
            vbo: None,
            copy: None,
            kawase: None,
            checker: None,
            composite: None,
            transform: None,
            scene: None,
            image_rt: None,
            blit_rt: None,
            vig_tex: None,
            vig_cache: (0, 0),
            blur_a: None,
            blur_b: None,
        }
    }

    /// Создать/пересоздать ресурсы под окно `w`×`h` (физические пиксели).
    /// Идемпотентно: без смены размеров - быстрый no-op.
    pub fn ensure(&mut self, gl: &glow::Context, w: i32, h: i32) -> anyhow::Result<()> {
        if w <= 0 || h <= 0 {
            anyhow::bail!("GlassGfx::ensure с нулевым viewport {w}x{h}");
        }
        // SAFETY: контекст current (BeforeRendering); все объекты - наши.
        unsafe {
            if self.is_es.is_none() {
                let version = gl.get_parameter_string(glow::VERSION);
                let is_es = version.contains("ES");
                tracing::debug!(target: "render", version = %version, is_es, "GlassGfx: версия GL");
                self.is_es = Some(is_es);
            }
            if self.vao.is_none() {
                let vao = gl
                    .create_vertex_array()
                    .map_err(|e| anyhow::anyhow!("создание VAO: {e}"))?;
                let vbo = gl
                    .create_buffer()
                    .map_err(|e| anyhow::anyhow!("создание VBO: {e}"))?;
                gl.bind_vertex_array(Some(vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                // Треугольник-стрип: 4 вершины фуллскрин-квада.
                let verts: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
                gl.buffer_data_u8_slice(
                    glow::ARRAY_BUFFER,
                    bytemuck_slice(&verts),
                    glow::STATIC_DRAW,
                );
                // a_pos - единственный атрибут, location 0.
                gl.enable_vertex_attrib_array(0);
                gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
                gl.bind_vertex_array(None);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                self.vao = Some(vao);
                self.vbo = Some(vbo);
            }
            let is_es = self.is_es.unwrap_or(false);
            if self.copy.is_none() {
                self.copy = Some(Self::compile(gl, is_es, VS, FS_COPY)?);
                self.kawase = Some(Self::compile(gl, is_es, VS, FS_KAWASE)?);
                self.checker = Some(Self::compile(gl, is_es, VS, FS_CHECKER)?);
                self.composite = Some(Self::compile(gl, is_es, VS, FS_COMPOSITE)?);
                self.transform = Some(Self::compile_color(gl, is_es)?);
            }
            let scene_fresh = self.scene.as_ref().is_none_or(|t| t.w != w || t.h != h);
            if scene_fresh {
                Self::drop_rt(gl, &mut self.scene);
                self.scene = Some(Self::create_rt(gl, w, h, "scene")?);
                Self::drop_rt(gl, &mut self.image_rt);
                self.image_rt = Some(Self::create_rt(gl, w, h, "image")?);
                Self::drop_rt(gl, &mut self.blit_rt);
                self.blit_rt = Some(Self::create_rt(gl, w, h, "blit")?);
                // Пинг-понг 1/4 разрешения - вместе со сценой.
                let (bw, bh) = ((w + 3) / 4, (h + 3) / 4);
                Self::drop_rt(gl, &mut self.blur_a);
                self.blur_a = Some(Self::create_rt(gl, bw, bh, "blur-a")?);
                Self::drop_rt(gl, &mut self.blur_b);
                self.blur_b = Some(Self::create_rt(gl, bw, bh, "blur-b")?);
            }
        }
        Ok(())
    }

    /// Таргет сцены (полное разрешение) для рендера пасса libplacebo.
    pub fn scene_target(&self) -> Option<RenderTarget> {
        self.scene.as_ref().map(Rt::target)
    }

    /// Таргет слоя изображения (для рендера тайлов при активном пассе
    /// трансформации): прозрачный premultiplied-слой над фоном.
    pub fn image_target(&self) -> Option<RenderTarget> {
        self.image_rt.as_ref().map(Rt::target)
    }

    /// Привязать слой изображения и очистить его прозрачным (перед рендером
    /// тайлов libplacebo - skip_target_clearing не трогает наш clear).
    ///
    /// SAFETY: контекст current (BeforeRendering).
    pub unsafe fn begin_image_pass(&self, gl: &glow::Context) {
        if let Some(rt) = &self.image_rt {
            unsafe {
                gl.bind_framebuffer(
                    glow::DRAW_FRAMEBUFFER,
                    Some(glow::NativeFramebuffer(rt.fbo)),
                );
                gl.viewport(0, 0, rt.w, rt.h);
                gl.disable(glow::SCISSOR_TEST);
                gl.disable(glow::BLEND);
                gl.clear_color(0.0, 0.0, 0.0, 0.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
        }
    }

    /// Единый пасс трансформации: слой тайлов (image_rt, прозрачный
    /// premultiplied) → сцена поверх фона (blending): поворот + зум
    /// автообрезки + маска границ + резкость-заготовка + точечная
    /// цветокоррекция + виньетка. Все параметры - uniform'ы (glUniform),
    /// шейдер компилируется один раз и НЕ перекомпилируется при движении
    /// ползунков.
    ///
    /// По завершении: сцена привязана, blend выключен.
    ///
    /// SAFETY: контекст current; состояние восстанавливает вызывающий.
    pub unsafe fn apply_transform(&self, gl: &glow::Context, p: &TransformUniforms) {
        let (Some(prog), Some(img_rt), Some(blit), Some(dst)) =
            (&self.transform, &self.image_rt, &self.blit_rt, &self.scene)
        else {
            return;
        };
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);

            // --- Pre-пасс резкости: image_rt → blit_rt (u_sharpen = 0 - копия).
            gl.bind_framebuffer(
                glow::DRAW_FRAMEBUFFER,
                Some(glow::NativeFramebuffer(blit.fbo)),
            );
            gl.viewport(0, 0, img_rt.w, img_rt.h);
            gl.use_program(Some(prog.sharpen));
            if let Some(loc) = prog.sharp(1) {
                gl.uniform_2_f32(Some(loc), img_rt.w as f32, img_rt.h as f32);
            }
            if let Some(loc) = prog.sharp(2) {
                gl.uniform_1_f32(Some(loc), p.sharpen);
            }
            bind_texture(gl, img_rt.tex);
            self.draw_quad(gl);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);

            gl.bind_framebuffer(
                glow::DRAW_FRAMEBUFFER,
                Some(glow::NativeFramebuffer(dst.fbo)),
            );
            gl.viewport(0, 0, dst.w, dst.h);
            // Прямая альфа: источник straight, приёмник непрозрачный фон.
            gl.enable(glow::BLEND);
            gl.blend_func_separate(
                glow::SRC_ALPHA,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
            );
            gl.use_program(Some(prog.program));
            // Индексы соответствуют GEO_UNIS.
            if let Some(loc) = prog.geo(1) {
                gl.uniform_2_f32(Some(loc), dst.w as f32, dst.h as f32);
            }
            if let Some(loc) = prog.geo(2) {
                gl.uniform_2_f32(Some(loc), p.center_x, p.win_h - p.center_y);
            }
            // u_mat: поворот по часовой (экран) с зумом; 0°/zoom=1 - тождество.
            let t = p.straighten_deg.to_radians();
            let inv = 1.0 / p.zoom.max(1.0);
            let (c, s) = (t.cos() * inv, t.sin() * inv);
            if let Some(loc) = prog.geo(3) {
                gl.uniform_4_f32(Some(loc), c, s, -s, c);
            }
            if let Some(loc) = prog.geo(4) {
                gl.uniform_1_f32(Some(loc), p.exposure);
            }
            if let Some(loc) = prog.geo(5) {
                gl.uniform_1_f32(Some(loc), p.brightness);
            }
            if let Some(loc) = prog.geo(6) {
                gl.uniform_1_f32(Some(loc), p.contrast);
            }
            if let Some(loc) = prog.geo(7) {
                gl.uniform_1_f32(Some(loc), p.saturation);
            }
            if let Some(loc) = prog.geo(8) {
                gl.uniform_1_f32(Some(loc), p.gamma);
            }
            if let Some(loc) = prog.geo(9) {
                gl.uniform_1_f32(Some(loc), p.shadows);
            }
            if let Some(loc) = prog.geo(10) {
                gl.uniform_1_f32(Some(loc), p.highlights);
            }
            if let Some(loc) = prog.geo(11) {
                gl.uniform_1_f32(Some(loc), p.temperature);
            }
            if let Some(loc) = prog.geo(12) {
                gl.uniform_1_f32(Some(loc), p.tint);
            }
            if let Some(loc) = prog.geo(13) {
                gl.uniform_1_f32(Some(loc), p.filter);
            }
            bind_texture(gl, blit.tex);
            self.draw_quad(gl);
            gl.disable(glow::BLEND);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Гарантировать актуальность виньеточной текстуры: 512×512 RGBA16F,
    /// RGB = множитель виньетки (может быть > 1 для светлой). Пересоздаётся
    /// только при смене силы виньетки или пропорции отображаемой области
    /// (зум масштабирует квад целиком - пересчёт не нужен).
    ///
    /// SAFETY: контекст current.
    pub fn ensure_vignette(&mut self, gl: &glow::Context, vignette: f32, aspect: f32) {
        let key = (vignette.to_bits(), aspect.to_bits());
        if self.vig_cache == key && self.vig_tex.is_some() {
            return;
        }
        {
            const SIDE: usize = 512;
            let aspect = aspect.max(0.05);
            // Полудиагональ прямоугольника с пропорцией aspect (высота = 1).
            let half_diag = 0.5 * (aspect * aspect + 1.0).sqrt();
            let mut data = Vec::with_capacity(SIDE * SIDE * 4);
            for j in 0..SIDE {
                let v = j as f32 / (SIDE - 1) as f32;
                for i in 0..SIDE {
                    let u = i as f32 / (SIDE - 1) as f32;
                    let dx = u * aspect - aspect / 2.0;
                    let dy = v - 0.5;
                    let r = ((dx * dx + dy * dy).sqrt() / half_diag).clamp(0.0, 2.0);
                    let vig = (1.0 + vignette * r * r).clamp(0.0, 4.0);
                    data.extend_from_slice(&[vig, vig, vig, 1.0]);
                }
            }
            if self.vig_tex.is_none() {
                // SAFETY: контекст current; новая текстура.
                let tex = unsafe { gl.create_texture() }
                    .map_err(|e| tracing::error!(target: "render", error = %e, "vig texture"))
                    .ok();
                let Some(tex) = tex else { return };
                unsafe {
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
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
                }
                self.vig_tex = Some(tex);
            }
            let Some(tex) = self.vig_tex else { return };
            // SAFETY: контекст current; заливка содержимого (RGBA16F, float).
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA16F as i32,
                    SIDE as i32,
                    SIDE as i32,
                    0,
                    glow::RGBA,
                    glow::FLOAT,
                    glow::PixelUnpackData::Slice(Some(bytemuck_slice(&data))),
                );
                gl.bind_texture(glow::TEXTURE_2D, None);
            }
            self.vig_cache = key;
        }
    }

    /// Нарисовать виньеточный квад: множитель RGB = vig накладывается на
    /// текущий FBO (сцену) умножением (blendFunc ZERO/SRC_COLOR) в
    /// прямоугольнике отображаемой области. Прямоугольник - физические
    /// пиксели окна, y вниз.
    ///
    /// SAFETY: контекст current; состояние восстанавливает вызывающий.
    /// `rect` - (x, y, w, h) отображаемой области, физ. px окна (y вниз).
    pub unsafe fn draw_vignette(
        &self,
        gl: &glow::Context,
        rect: (f32, f32, f32, f32),
        win: (f32, f32),
    ) {
        let (x, y, w, h) = rect;
        let (win_w, win_h) = win;
        let (Some(tp), Some(tex)) = (&self.transform, &self.vig_tex) else {
            return;
        };
        let prog = tp.vig;
        // NDC: x слева-направо, y переворачивается (окно y вниз → GL y вверх).
        let nx0 = x / win_w * 2.0 - 1.0;
        let nx1 = (x + w) / win_w * 2.0 - 1.0;
        let ny0 = 1.0 - (y + h) / win_h * 2.0;
        let ny1 = 1.0 - y / win_h * 2.0;
        unsafe {
            gl.viewport(0, 0, win_w as i32, win_h as i32);
            gl.disable(glow::SCISSOR_TEST);
            // dst = dst * src.rgb (умножение виньеточным множителем).
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ZERO, glow::SRC_COLOR);
            gl.use_program(Some(prog));
            if let Some(loc) = tp.u_ndc.as_ref() {
                gl.uniform_4_f32(Some(loc), nx0, ny0, nx1, ny1);
            }
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(*tex));
            self.draw_quad(gl);
            gl.blend_func(glow::ONE, glow::ZERO);
            gl.disable(glow::BLEND);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Привязать сцену: FBO + viewport. Вызывается ДО рендера пасса.
    ///
    /// SAFETY: контекст current (BeforeRendering).
    pub unsafe fn bind_scene(&self, gl: &glow::Context) {
        if let Some(rt) = &self.scene {
            unsafe {
                gl.bind_framebuffer(
                    glow::DRAW_FRAMEBUFFER,
                    Some(glow::NativeFramebuffer(rt.fbo)),
                );
                gl.viewport(0, 0, rt.w, rt.h);
                gl.disable(glow::SCISSOR_TEST);
                gl.disable(glow::BLEND);
            }
        }
    }

    /// Нарисовать шахматный фон в текущий FBO/viewport (ячейка `cell` физ. px).
    ///
    /// SAFETY: контекст current; программа/VAO/текстуры перевязываются,
    /// исходное состояние восстанавливает GlStateGuard вызывающей стороны.
    pub unsafe fn draw_checkerboard(&self, gl: &glow::Context, cell: f32) {
        let Some(prog) = &self.checker else { return };
        unsafe {
            gl.use_program(Some(prog.program));
            if let Some(loc) = prog.u_cell {
                gl.uniform_1_f32(Some(&loc), cell);
            }
            self.draw_quad(gl);
        }
    }

    /// Блюр сцены (Kawase 1/4, 2 прохода) и композит в экранный FBO:
    /// сначала сцена целиком (резкий кадр), затем размытая копия строго
    /// в прямоугольниках панелей (scissor).
    ///
    /// По завершении экранный FBO привязан, viewport восстановлен, scissor
    /// выключен. `screen_fbo` - FBO FemtoVG (из GlStateGuard::current_fbo),
    /// `vp_w/h` - физический размер окна. Прямоугольники - физические
    /// пиксели, y вниз.
    ///
    /// SAFETY: контекст current; состояние (программа/VAO/текстура/scissor)
    /// восстанавливает GlStateGuard вызывающей стороны.
    pub unsafe fn blur_and_composite(
        &self,
        gl: &glow::Context,
        screen_fbo: i32,
        vp_w: i32,
        vp_h: i32,
        rects: &[GlassRect],
    ) {
        let (Some(scene), Some(a), Some(b)) = (&self.scene, &self.blur_a, &self.blur_b) else {
            return;
        };
        let screen = u32::try_from(screen_fbo.max(0))
            .ok()
            .and_then(NonZeroU32::new);
        let copy = self.copy.as_ref().expect("ensure создал программы");
        let kawase = self.kawase.as_ref().expect("ensure создал программы");
        let composite = self.composite.as_ref().expect("ensure создал программы");
        unsafe {
            // 1. Даунскейл сцены -> A (билинейный сэмпл при меньшем viewport).
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(glow::NativeFramebuffer(a.fbo)));
            gl.viewport(0, 0, a.w, a.h);
            gl.use_program(Some(copy.program));
            bind_texture(gl, scene.tex);
            self.draw_quad(gl);

            // 2. Kawase-проходы A -> B -> A (растущий радиус).
            for (dst, src, radius) in [(&b, a, 1.0f32), (&a, b, 2.2f32)] {
                gl.bind_framebuffer(
                    glow::DRAW_FRAMEBUFFER,
                    Some(glow::NativeFramebuffer(dst.fbo)),
                );
                gl.viewport(0, 0, dst.w, dst.h);
                gl.use_program(Some(kawase.program));
                if let Some(loc) = kawase.u_halfpixel {
                    gl.uniform_2_f32(
                        Some(&loc),
                        radius * 1.5 / src.w.max(1) as f32,
                        radius * 1.5 / src.h.max(1) as f32,
                    );
                }
                bind_texture(gl, src.tex);
                self.draw_quad(gl);
            }

            // 3. Сцена целиком -> экран (резкий кадр).
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, screen.map(glow::NativeFramebuffer));
            gl.viewport(0, 0, vp_w, vp_h);
            gl.disable(glow::SCISSOR_TEST);
            gl.use_program(Some(copy.program));
            bind_texture(gl, scene.tex);
            self.draw_quad(gl);

            // 4. Размытый слой строго в прямоугольниках панелей со скруглёнными углами.
            if !rects.is_empty() {
                gl.use_program(Some(composite.program));
                if let Some(loc) = composite.u_sat.as_ref() {
                    gl.uniform_1_f32(Some(loc), 1.3);
                }
                bind_texture(gl, a.tex);
                gl.enable(glow::SCISSOR_TEST);
                gl.enable(glow::BLEND);
                gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                for r in rects {
                    // y вниз -> GL scissor (y вверх), с клампом в окно.
                    let x0 = r.x.floor().max(0.0) as i32;
                    let y0 = (vp_h as f32 - r.y - r.h).floor().max(0.0) as i32;
                    let w = r.w.ceil().min(vp_w as f32 - x0 as f32).max(0.0) as i32;
                    let h = r.h.ceil().min(vp_h as f32 - y0 as f32).max(0.0) as i32;
                    if w == 0 || h == 0 {
                        continue;
                    }
                    let cx = r.x + r.w * 0.5;
                    let cy = (vp_h as f32 - r.y) - r.h * 0.5;
                    let hw = r.w * 0.5;
                    let hh = r.h * 0.5;
                    if let Some(loc) = composite.u_rect.as_ref() {
                        gl.uniform_4_f32(Some(loc), cx, cy, hw, hh);
                    }
                    if let Some(loc) = composite.u_radius.as_ref() {
                        gl.uniform_1_f32(Some(loc), r.radius);
                    }
                    gl.scissor(x0, y0, w, h);
                    self.draw_quad(gl);
                }
                gl.disable(glow::BLEND);
                gl.disable(glow::SCISSOR_TEST);
            }

            // Femtovg не ждёт привязанных наших объектов.
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    /// Отрисовать квад текущей программой (VAO + 4 вершины).
    ///
    /// SAFETY: контекст current, программа/bindings установлены вызывающим.
    unsafe fn draw_quad(&self, gl: &glow::Context) {
        unsafe {
            gl.bind_vertex_array(self.vao);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Компиляция программы + локации известных uniform'ов (сэмплер всегда
    /// в TEXTURE0 - юнит по умолчанию).
    ///
    /// SAFETY: контекст current.
    unsafe fn compile(gl: &glow::Context, is_es: bool, vs: &str, fs: &str) -> anyhow::Result<Prog> {
        let version = if is_es {
            "#version 300 es\nprecision mediump float;\n"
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
                let ok = gl.get_shader_compile_status(sh);
                let log = gl.get_shader_info_log(sh);
                anyhow::ensure!(ok, "шейдер не скомпилировался: {log}");
            }
            Ok(sh)
        };

        // SAFETY: только что созданные шейдеры; программа новая.
        unsafe {
            let vsh = shader(glow::VERTEX_SHADER, &vs)?;
            let fsh = shader(glow::FRAGMENT_SHADER, &fs)?;
            let program = gl
                .create_program()
                .map_err(|e| anyhow::anyhow!("create_program: {e}"))?;
            gl.attach_shader(program, vsh);
            gl.attach_shader(program, fsh);
            // a_pos - единственный атрибут; фиксируем location 0 (до линковки).
            gl.bind_attrib_location(program, 0, "a_pos");
            gl.link_program(program);
            gl.delete_shader(vsh);
            gl.delete_shader(fsh);
            anyhow::ensure!(
                gl.get_program_link_status(program),
                "линковка программы: {}",
                gl.get_program_info_log(program)
            );
            let u = |name: &str| gl.get_uniform_location(program, name);
            let prog = Prog {
                program,
                u_halfpixel: u("u_halfpixel"),
                u_sat: u("u_sat"),
                u_cell: u("u_cell"),
                u_rect: u("u_rect"),
                u_radius: u("u_radius"),
            };
            Ok(prog)
        }
    }

    /// Компиляция программы трансформации с локациями uniform'ов.
    ///
    /// SAFETY: контекст current.
    unsafe fn compile_color(gl: &glow::Context, is_es: bool) -> anyhow::Result<ColorProg> {
        // SAFETY: контекст current; программа создаётся и линкуется здесь.
        let prog = unsafe { Self::compile(gl, is_es, VS, FS_GEO)? };
        // SAFETY: валидная слинкованная программа.
        let u = unsafe {
            GEO_UNIS
                .iter()
                .map(|n| gl.get_uniform_location(prog.program, n))
                .collect()
        };
        // SAFETY: контекст current; программа резкости.
        let sharp = unsafe { Self::compile(gl, is_es, VS, FS_SHARPEN)? };
        // SAFETY: валидная слинкованная программа.
        let u_sharp = unsafe {
            SHARPEN_UNIS
                .iter()
                .map(|n| gl.get_uniform_location(sharp.program, n))
                .collect()
        };
        // SAFETY: контекст current; программа виньеточного квада.
        let vig = unsafe { Self::compile(gl, is_es, VS_VIG, FS_COPY)? };
        // SAFETY: валидная слинкованная программа.
        let u_ndc = unsafe { gl.get_uniform_location(vig.program, "u_ndc") };
        Ok(ColorProg {
            program: prog.program,
            u,
            sharpen: sharp.program,
            u_sharp,
            vig: vig.program,
            u_ndc,
        })
    }

    /// Создание RGBA8-таргета (текстура с LINEAR/CLAMP + FBO).
    ///
    /// SAFETY: контекст current.
    unsafe fn create_rt(gl: &glow::Context, w: i32, h: i32, name: &str) -> anyhow::Result<Rt> {
        unsafe {
            let tex = gl
                .create_texture()
                .map_err(|e| anyhow::anyhow!("текстура {name}: {e}"))?;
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
                .map_err(|e| anyhow::anyhow!("FBO {name}: {e}"))?;
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            anyhow::ensure!(
                status == glow::FRAMEBUFFER_COMPLETE,
                "FBO {name} неполон (статус 0x{status:x})"
            );
            let (nz_tex, nz_fbo) = (NonZeroU32::new(tex.0.get()), NonZeroU32::new(fbo.0.get()));
            let (Some(tex), Some(fbo)) = (nz_tex, nz_fbo) else {
                anyhow::bail!("нулевые хэндлы FBO {name}");
            };
            Ok(Rt { tex, fbo, w, h })
        }
    }

    /// Уничтожение таргета (ассоциированная функция: без заёма self).
    ///
    /// SAFETY: контекст current; хэндлы принадлежат нам.
    unsafe fn drop_rt(gl: &glow::Context, rt: &mut Option<Rt>) {
        if let Some(t) = rt.take() {
            unsafe {
                gl.delete_framebuffer(glow::NativeFramebuffer(t.fbo));
                gl.delete_texture(glow::NativeTexture(t.tex));
            }
        }
    }

    /// Полное освобождение (teardown).
    ///
    /// SAFETY: контекст current.
    pub unsafe fn destroy(&mut self, gl: &glow::Context) {
        unsafe {
            Self::drop_rt(gl, &mut self.scene);
            Self::drop_rt(gl, &mut self.image_rt);
            Self::drop_rt(gl, &mut self.blit_rt);
            Self::drop_rt(gl, &mut self.blur_a);
            Self::drop_rt(gl, &mut self.blur_b);
            for p in [
                self.copy.take(),
                self.kawase.take(),
                self.checker.take(),
                self.composite.take(),
            ]
            .into_iter()
            .flatten()
            {
                gl.delete_program(p.program);
            }
            if let Some(p) = self.transform.take() {
                gl.delete_program(p.program);
                gl.delete_program(p.sharpen);
                gl.delete_program(p.vig);
            }
            if let Some(t) = self.vig_tex.take() {
                gl.delete_texture(t);
            }
            if let Some(vbo) = self.vbo.take() {
                gl.delete_buffer(vbo);
            }
            if let Some(vao) = self.vao.take() {
                gl.delete_vertex_array(vao);
            }
        }
    }
}

/// Привязать текстуру к TEXTURE0.
///
/// SAFETY: контекст current.
unsafe fn bind_texture(gl: &glow::Context, tex: NonZeroU32) {
    unsafe {
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(glow::NativeTexture(tex)));
    }
}

/// &[f32] -> &[u8] для buffer_data (без bytemuck-зависимости).
fn bytemuck_slice(v: &[f32]) -> &[u8] {
    // SAFETY: f32 - POD, длина байтов ровно в 4 раза больше.
    unsafe { core::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 4) }
}

#[cfg(test)]
mod tests {
    /// Логика композита не тестируется без GL-контекста; проверяем чистую
    /// часть - размеры 1/4-таргетов (округление вверх) для пинг-понга блюра.
    #[test]
    fn quarter_size_rounds_up() {
        for (w, h, ew, eh) in [(100, 100, 25, 25), (101, 103, 26, 26), (1, 1, 1, 1)] {
            assert_eq!(((w + 3) / 4, (h + 3) / 4), (ew, eh));
        }
    }
}
