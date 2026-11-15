//! `GlStateGuard`: сохранение и восстановление состояния OpenGL-контекста
//! вокруг вызовов libplacebo (AGENT.md, инвариант 1).
//!
//! Slint/FemtoVG рисует UI в том же контексте после нашего underlay-кадра,
//! поэтому всё, что libplacebo меняет (FBO, viewport, scissor, blend,
//! привязки текстур/буферов/программа), обязано быть восстановлено.

use core::num::NonZeroU32;

use glow::HasContext;

/// Снимок состояния контекста, достаточный для FemtoVG.
#[derive(Debug, Clone, Copy)]
struct Saved {
    draw_fbo: i32,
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
    texture_binding_2d: i32,
    current_program: i32,
    vertex_array_binding: i32,
    array_buffer_binding: i32,
    element_array_buffer_binding: i32,
}

/// i32-хэндл из `glGetInteger` -> опциональный glow-объект (`0` = `None`).
fn native<T>(id: i32, ctor: fn(NonZeroU32) -> T) -> Option<T> {
    u32::try_from(id)
        .ok()
        .and_then(NonZeroU32::new)
        .map(ctor)
}

/// RAII-обёртка: на создании — сохраняет состояние и выключает scissor/blend,
/// на `Drop` — восстанавливает всё обратно.
pub struct GlStateGuard<'a> {
    gl: &'a glow::Context,
    saved: Saved,
}

impl<'a> GlStateGuard<'a> {
    pub fn new(gl: &'a glow::Context) -> Self {
        // SAFETY: все вызовы — чистые запросы состояния; контекст гарантированно
        // current внутри RenderingState::BeforeRendering (документация Slint).
        unsafe {
            let mut viewport = [0; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            let mut scissor_box = [0; 4];
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box);

            let saved = Saved {
                draw_fbo: gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING),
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
                active_texture: gl.get_parameter_i32(glow::ACTIVE_TEXTURE) as u32,
                texture_binding_2d: gl.get_parameter_i32(glow::TEXTURE_BINDING_2D),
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
}

impl Drop for GlStateGuard<'_> {
    fn drop(&mut self) {
        let s = self.saved;
        // SAFETY: восстановление снимка, сделанного в `new`.
        unsafe {
            let gl = self.gl;

            gl.bind_vertex_array(native(s.vertex_array_binding, glow::NativeVertexArray));
            gl.bind_buffer(
                glow::ELEMENT_ARRAY_BUFFER,
                native(s.element_array_buffer_binding, glow::NativeBuffer),
            );
            gl.bind_buffer(
                glow::ARRAY_BUFFER,
                native(s.array_buffer_binding, glow::NativeBuffer),
            );
            gl.bind_framebuffer(
                glow::DRAW_FRAMEBUFFER,
                native(s.draw_fbo, glow::NativeFramebuffer),
            );
            gl.use_program(native(s.current_program, glow::NativeProgram));

            gl.active_texture(s.active_texture);
            gl.bind_texture(
                glow::TEXTURE_2D,
                native(s.texture_binding_2d, glow::NativeTexture),
            );

            gl.viewport(s.viewport[0], s.viewport[1], s.viewport[2], s.viewport[3]);
            gl.scissor(
                s.scissor_box[0],
                s.scissor_box[1],
                s.scissor_box[2],
                s.scissor_box[3],
            );
            if s.scissor_enabled {
                gl.enable(glow::SCISSOR_TEST);
            }
            gl.blend_func_separate(
                s.blend_src_rgb,
                s.blend_dst_rgb,
                s.blend_src_alpha,
                s.blend_dst_alpha,
            );
            gl.blend_equation_separate(s.blend_equation_rgb, s.blend_equation_alpha);
            if s.blend_enabled {
                gl.enable(glow::BLEND);
            }
        }
    }
}
