// Standalone native reference. No Koma, video decoder, user profile or correction shaders.
#include <EGL/egl.h>
#include <GLES3/gl3.h>
#include <libplacebo/opengl.h>
#include <libplacebo/renderer.h>
#include <libplacebo/utils/libav.h>
#include <libswscale/swscale.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "failed: %s\n", #expr); exit(2); } } while (0)
enum { W = 128, H = 64 };
// Flat limited-range BT.709 patches. Keep transfer identical at both ends
// so the independent reference tests nonlinear RGB codes, not a display EOTF.
static const int patches[][3] = {{16,128,128}, {235,128,128}, {126,128,128}, {81,90,200}};
static const int rgb[][3] = {{0,0,0}, {255,255,255}, {128,128,128}, {205,45,0}};

static AVFrame *fixture(enum AVPixelFormat fmt)
{
    AVFrame *f = av_frame_alloc();
    CHECK(f);
    f->format = fmt;
    f->width = W;
    f->height = H;
    f->colorspace = AVCOL_SPC_BT709;
    f->color_range = AVCOL_RANGE_MPEG;
    f->color_primaries = AVCOL_PRI_BT709;
    f->color_trc = AVCOL_TRC_IEC61966_2_1;
    f->chroma_location = AVCHROMA_LOC_LEFT;
    CHECK(av_frame_get_buffer(f, 32) >= 0);
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(fmt);
    for (int c = 0; c < 3; c++) {
        AVComponentDescriptor a = d->comp[c];
        int w = c ? W/2 : W, h = c ? H/2 : H;
        for (int y = 0; y < h; y++)
            for (int x = 0; x < w; x++) {
                int v = patches[x * 4 / w][c] << (a.depth - 8 + a.shift);
                uint8_t *p = f->data[a.plane] + y * f->linesize[a.plane] + x * a.step + a.offset;
                p[0] = v;
                if (a.depth > 8) p[1] = v >> 8;
            }
    }
    return f;
}

static int measure(const char *label, uint8_t *out)
{
    int max = 0;
    printf(" %s", label);
    for (int i = 0; i < 4; i++) {
        uint8_t *p = out + ((H/2)*W + (2*i+1)*W/8)*4;
        printf(" %d,%d,%d", p[0], p[1], p[2]);
        for (int c = 0; c < 3; c++) {
            int diff = abs(p[c] - rgb[i][c]);
            if (diff > max) max = diff;
        }
    }
    printf(" max=%d\n", max);
    return max;
}

static void probe(pl_gpu gpu, pl_renderer rr, enum AVPixelFormat fmt, bool legacy)
{
    AVFrame *f = fixture(fmt);
    struct pl_frame src;
    pl_frame_from_avframe(&src, f);
    struct pl_plane_data data[4] = {0};
    int n = pl_plane_data_from_pixfmt(data, &src.repr.bits, fmt);
    CHECK(n > 0 && n == src.num_planes);
    // Reproduce HEAD's missing bit encoding and P010 UV step in isolation.
    // NV12's second sample is still available in RG8 despite its omitted map.
    if (legacy) {
        src.repr.bits = (struct pl_bit_encoding){0};
        if (fmt == AV_PIX_FMT_P010LE) {
            data[1].pixel_stride = 2;
            data[1].component_size[1] = 0;
        }
    }
    printf("%s %s bits=%d/%d/%d", av_get_pix_fmt_name(fmt), legacy ? "legacy" : "native",
           src.repr.bits.sample_depth, src.repr.bits.color_depth, src.repr.bits.bit_shift);
    pl_tex tex[4] = {0};
    for (int p = 0; p < n; p++) {
        data[p].width = p ? W/2 : W;
        data[p].height = p ? H/2 : H;
        data[p].pixels = f->data[p];
        data[p].row_stride = f->linesize[p];
        CHECK(pl_upload_plane(gpu, &src.planes[p], &tex[p], &data[p]));
        printf(" %s", tex[p]->params.format->name);
        if (legacy && p == 1 && fmt == AV_PIX_FMT_P010LE) {
            src.planes[p].components = 2;
            src.planes[p].component_mapping[1] = 2;
        }
    }
    pl_tex dst = pl_tex_create(gpu, pl_tex_params(.w=W, .h=H,
        .format=pl_find_named_fmt(gpu, "rgba8"), .renderable=true));
    CHECK(dst);
    struct pl_frame target = {
        .num_planes=1, .planes={{.texture=dst, .components=4, .component_mapping={0,1,2,3}}},
        .repr=pl_color_repr_rgb, .color=pl_color_space_srgb,
    };
    CHECK(pl_render_image(rr, &src, &target, &pl_render_default_params));
    uint8_t out[W*H*4 + AV_INPUT_BUFFER_PADDING_SIZE];
    // GLES does not require host-readable textures. Read the rendered FBO.
    GLuint fbo = 0;
    pl_opengl_unwrap(gpu, dst, NULL, NULL, &fbo);
    CHECK(fbo);
    glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
    CHECK(glCheckFramebufferStatus(GL_READ_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE);
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, out);
    CHECK(glGetError() == GL_NO_ERROR);
    glBindFramebuffer(GL_READ_FRAMEBUFFER, 0);
    int err = measure("GL", out);
    if (!legacy) CHECK(err <= 3);
    if (legacy && fmt == AV_PIX_FMT_YUV420P10LE) CHECK(err > 100);
    struct SwsContext *s = sws_getContext(W,H,fmt,W,H,AV_PIX_FMT_RGBA,SWS_BILINEAR,NULL,NULL,NULL);
    CHECK(s);
    if (!legacy) {
        const int *m = sws_getCoefficients(SWS_CS_ITU709);
        CHECK(sws_setColorspaceDetails(s,m,0,m,1,0,1<<16,1<<16) >= 0);
    }
    uint8_t *dst_data[4] = {out};
    int stride[4] = {W*4};
    CHECK(sws_scale(s, (const uint8_t *const *)f->data, f->linesize, 0,H,dst_data,stride) == H);
    err = measure("sws", out);
    if (!legacy) CHECK(err <= 3);
    sws_freeContext(s);
    pl_tex_destroy(gpu, &dst);
    for (int i = 0; i < n; i++) pl_tex_destroy(gpu, &tex[i]);
    av_frame_free(&f);
}

int main(void)
{
    EGLDisplay display = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    CHECK(eglInitialize(display, NULL, NULL));
    EGLConfig cfg;
    EGLint count;
    const EGLint attr[] = {EGL_SURFACE_TYPE,EGL_PBUFFER_BIT,EGL_RENDERABLE_TYPE,EGL_OPENGL_ES3_BIT,EGL_NONE};
    CHECK(eglChooseConfig(display, attr, &cfg, 1, &count) && count);
    const EGLint version[] = {EGL_CONTEXT_CLIENT_VERSION,3,EGL_NONE};
    EGLContext ctx = eglCreateContext(display, cfg, EGL_NO_CONTEXT, version);
    const EGLint size[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_NONE};
    EGLSurface surface = eglCreatePbufferSurface(display, cfg, size);
    CHECK(ctx && surface && eglMakeCurrent(display, surface, surface, ctx));
    printf("%s %s\n", glGetString(GL_RENDERER), glGetString(GL_VERSION));
    pl_log log = pl_log_create(PL_API_VER, pl_log_params(.log_cb=pl_log_simple, .log_level=PL_LOG_ERR));
    pl_opengl gl = pl_opengl_create(log, pl_opengl_params(.get_proc_addr=eglGetProcAddress, .allow_software=true));
    CHECK(gl);
    pl_renderer rr = pl_renderer_create(log, gl->gpu);
    CHECK(rr);
    for (int old = 1; old >= 0; old--) {
        probe(gl->gpu, rr, AV_PIX_FMT_YUV420P10LE, old);
        probe(gl->gpu, rr, AV_PIX_FMT_P010LE, old);
        probe(gl->gpu, rr, AV_PIX_FMT_NV12, old);
    }
    pl_renderer_destroy(&rr);
    pl_opengl_destroy(&gl);
    pl_log_destroy(&log);
    eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroySurface(display, surface);
    eglDestroyContext(display, ctx);
    eglTerminate(display);
    return 0;
}
