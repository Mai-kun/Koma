//! `GlStateGuard`: сохранение и восстановление состояния OpenGL-контекста
//! вокруг вызовов libplacebo (AGENT.md, инвариант 1).
//!
//! Slint/FemtoVG рисует UI в том же контексте после нашего underlay-кадра,
//! поэтому всё, что libplacebo меняет (FBO, viewport, scissor, blend,
//! привязки текстур/буферов/программа), обязано быть восстановлено.

use core::num::NonZeroU32;

use glow::HasContext;

// Настройки адресации клиентской памяти, доступные в GLES 3.0.
const UNPACK: [u32; 6] = [
    glow::UNPACK_ALIGNMENT,
    glow::UNPACK_ROW_LENGTH,
    glow::UNPACK_SKIP_ROWS,
    glow::UNPACK_SKIP_PIXELS,
    glow::UNPACK_IMAGE_HEIGHT,
    glow::UNPACK_SKIP_IMAGES,
];
const PACK: [u32; 4] = [
    glow::PACK_ALIGNMENT,
    glow::PACK_ROW_LENGTH,
    glow::PACK_SKIP_ROWS,
    glow::PACK_SKIP_PIXELS,
];

/// Снимок состояния контекста, достаточный для FemtoVG.
#[derive(Debug, Clone, Copy)]
struct Saved {
    draw_fbo: i32,
    read_fbo: i32,
    clear_color: [f32; 4],
    unpack: [i32; UNPACK.len()],
    unpack_buffer: Option<glow::NativeBuffer>,
    depth_enabled: bool,
    stencil_enabled: bool,
    viewport: [i32; 4],
    scissor_box: [i32; 4],
    scissor_enabled: bool,
    blend_enabled: bool,
    blend_src_rgb: u32,
    blend_dst_rgb: u32,
    blend_src_alpha: u32,
    blend_dst_alpha: u32,
    blend_equation_rgb: u32,
    blend_equation_alpha: u32,
    active_texture: u32,
    texture_2d: Option<glow::NativeTexture>,
    texture_2d_zero: Option<glow::NativeTexture>,
    sampler_zero: Option<glow::NativeSampler>,
    current_program: i32,
    vertex_array_binding: i32,
    array_buffer_binding: i32,
    element_array_buffer_binding: i32,
}

/// i32-хэндл из `glGetInteger` -> опциональный glow-объект (`0` = `None`).
fn native<T>(id: i32, ctor: fn(NonZeroU32) -> T) -> Option<T> {
    u32::try_from(id).ok().and_then(NonZeroU32::new).map(ctor)
}

/// RAII-обёртка: на создании — сохраняет состояние и выключает scissor/blend,
/// на `Drop` — восстанавливает всё обратно.
pub struct GlStateGuard<'a> {
    gl: &'a glow::Context,
    saved: Saved,
}

impl<'a> GlStateGuard<'a> {
    pub fn new(gl: &'a glow::Context) -> Self {
        // SAFETY: контекст current внутри rendering notifier Slint.
        unsafe {
            let mut viewport = [0; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            let mut scissor_box = [0; 4];
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box);
            let mut clear_color = [0.0; 4];
            gl.get_parameter_f32_slice(glow::COLOR_CLEAR_VALUE, &mut clear_color);
            // gfx.rs и цветокоррекция видео явно используют TEXTURE0.
            let active_texture = gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32;
            let texture_2d = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let texture_2d_zero = if active_texture == glow::TEXTURE0 {
                texture_2d
            } else {
                gl.active_texture(glow::TEXTURE0);
                gl.get_parameter_texture(glow::TEXTURE_BINDING_2D)
            };

            let saved = Saved {
                clear_color,
                unpack: UNPACK.map(|param| gl.get_parameter_i32(param)),
                unpack_buffer: gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING),
                draw_fbo: gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING),
                read_fbo: gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING),
                depth_enabled: gl.is_enabled(glow::DEPTH_TEST),
                stencil_enabled: gl.is_enabled(glow::STENCIL_TEST),
                viewport,
                scissor_box,
                scissor_enabled: gl.is_enabled(glow::SCISSOR_TEST),
                blend_enabled: gl.is_enabled(glow::BLEND),
                blend_src_rgb: gl.get_parameter_i32(glow::BLEND_SRC_RGB) as u32,
                blend_dst_rgb: gl.get_parameter_i32(glow::BLEND_DST_RGB) as u32,
                blend_src_alpha: gl.get_parameter_i32(glow::BLEND_SRC_ALPHA) as u32,
                blend_dst_alpha: gl.get_parameter_i32(glow::BLEND_DST_ALPHA) as u32,
                blend_equation_rgb: gl.get_parameter_i32(glow::BLEND_EQUATION_RGB) as u32,
                blend_equation_alpha: gl.get_parameter_i32(glow::BLEND_EQUATION_ALPHA) as u32,
                active_texture,
                texture_2d,
                texture_2d_zero,
                sampler_zero: gl.get_parameter_sampler(glow::SAMPLER_BINDING),
                current_program: gl.get_parameter_i32(glow::CURRENT_PROGRAM),
                vertex_array_binding: gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING),
                array_buffer_binding: gl.get_parameter_i32(glow::ARRAY_BUFFER_BINDING),
                element_array_buffer_binding: gl
                    .get_parameter_i32(glow::ELEMENT_ARRAY_BUFFER_BINDING),
            };

            // FemtoVG может оставить включённый scissor — libplacebo должен
            // видеть весь target-фрейм, иначе кадр обрежется. То же со
            // stencil: FemtoVG клиппирует скруглённые пути через трафарет —
            // оставленная маска обрезала фуллскрин-квады наших GL-пассов
            // (gfx.rs) до формы последнего пути (круг/панель).
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::STENCIL_TEST);
            gl.disable(glow::DEPTH_TEST);
            if saved.sampler_zero.is_some() {
                gl.bind_sampler(0, None);
            }
            // При активном PBO адрес плана трактуется как смещение в буфере.
            if saved.unpack_buffer.is_some() {
                gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            }
            for ((param, value), default) in
                UNPACK.into_iter().zip(saved.unpack).zip([4, 0, 0, 0, 0, 0])
            {
                if value != default {
                    gl.pixel_store_i32(param, default);
                }
            }

            Self { gl, saved }
        }
    }

    /// Текущий привязанный draw-framebuffer (`GL_FRAMEBUFFER_BINDING`).
    /// Передаётся в `pl_opengl_wrap_params.framebuffer` — не хардкодим `0`:
    /// Slint/Wayland может рендерить во внешний FBO.
    pub fn current_fbo(&self) -> i32 {
        self.saved.draw_fbo
    }

    /// Текущий `GL_VIEWPORT` — физический размер фреймбуфера в пикселях.
    pub fn viewport(&self) -> [i32; 4] {
        self.saved.viewport
    }

    /// Диагностическое чтение цели underlay. Первая строка — нижняя.
    pub fn read_rgba(&self) -> anyhow::Result<(u32, u32, Vec<u8>)> {
        let [_, _, w, h] = self.saved.viewport;
        anyhow::ensure!(w > 0 && h > 0, "пустая область кадра");
        let len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("слишком большой кадр"))?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(len)?;
        pixels.resize(len, 0);

        // SAFETY: контекст current. Без PBO, пропусков и дополнения строк
        // ReadPixels пишет ровно w*h*4 байт. PACK нужен только для диагностики.
        unsafe {
            let gl = self.gl;
            let pack = PACK.map(|param| gl.get_parameter_i32(param));
            let buffer = gl.get_parameter_buffer(glow::PIXEL_PACK_BUFFER_BINDING);
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            for (param, value) in PACK.into_iter().zip([1, 0, 0, 0]) {
                gl.pixel_store_i32(param, value);
            }
            // READ_FRAMEBUFFER восстанавливается в Drop. READ_BUFFER хранится
            // в самом FBO, поэтому возвращаем его до смены привязки.
            let fbo = native(self.saved.draw_fbo, glow::NativeFramebuffer);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, fbo);
            let previous = gl.get_parameter_i32(glow::READ_BUFFER) as u32;
            gl.read_buffer(if fbo.is_some() {
                glow::COLOR_ATTACHMENT0
            } else {
                glow::BACK
            });
            gl.read_pixels(
                0,
                0,
                w,
                h,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );
            gl.read_buffer(previous);
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, buffer);
            for (param, value) in PACK.into_iter().zip(pack) {
                gl.pixel_store_i32(param, value);
            }
            let error = gl.get_error();
            anyhow::ensure!(
                error == glow::NO_ERROR,
                "ошибка GL при захвате кадра: {error:#x}"
            );
        }
        Ok((w as u32, h as u32, pixels))
    }
}

impl Drop for GlStateGuard<'_> {
    fn drop(&mut self) {
        let s = self.saved;
        // SAFETY: восстановление снимка, сделанного в `new`.
        unsafe {
            let gl = self.gl;

            gl.bind_vertex_array(native(s.vertex_array_binding, glow::NativeVertexArray));
            // Desktop core profiles reject changes to the element binding
            // without a VAO. GLES also supports the default vertex array.
            if s.vertex_array_binding != 0
                || gl.version().is_embedded
                || s.element_array_buffer_binding != 0
            {
                gl.bind_buffer(
                    glow::ELEMENT_ARRAY_BUFFER,
                    native(s.element_array_buffer_binding, glow::NativeBuffer),
                );
            }
            gl.bind_buffer(
                glow::ARRAY_BUFFER,
                native(s.array_buffer_binding, glow::NativeBuffer),
            );
            gl.bind_framebuffer(
                glow::DRAW_FRAMEBUFFER,
                native(s.draw_fbo, glow::NativeFramebuffer),
            );
            gl.bind_framebuffer(
                glow::READ_FRAMEBUFFER,
                native(s.read_fbo, glow::NativeFramebuffer),
            );
            gl.use_program(native(s.current_program, glow::NativeProgram));

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, s.texture_2d_zero);
            gl.bind_sampler(0, s.sampler_zero);
            if s.active_texture != glow::TEXTURE0 {
                gl.active_texture(s.active_texture);
                gl.bind_texture(glow::TEXTURE_2D, s.texture_2d);
            }
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, s.unpack_buffer);
            for (param, value) in UNPACK.into_iter().zip(s.unpack) {
                gl.pixel_store_i32(param, value);
            }
            let [r, g, b, a] = s.clear_color;
            gl.clear_color(r, g, b, a);

            gl.viewport(s.viewport[0], s.viewport[1], s.viewport[2], s.viewport[3]);
            gl.scissor(
                s.scissor_box[0],
                s.scissor_box[1],
                s.scissor_box[2],
                s.scissor_box[3],
            );
            for (cap, enabled) in [
                (glow::SCISSOR_TEST, s.scissor_enabled),
                (glow::DEPTH_TEST, s.depth_enabled),
                (glow::STENCIL_TEST, s.stencil_enabled),
                (glow::BLEND, s.blend_enabled),
            ] {
                if enabled {
                    gl.enable(cap);
                } else {
                    gl.disable(cap);
                }
            }
            gl.blend_func_separate(
                s.blend_src_rgb,
                s.blend_dst_rgb,
                s.blend_src_alpha,
                s.blend_dst_alpha,
            );
            gl.blend_equation_separate(s.blend_equation_rgb, s.blend_equation_alpha);
        }
    }
}
