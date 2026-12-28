/* SPDX-License-Identifier: GPL-3.0-only
 * System-memory NV12/P010 bridge for Koma's Windows FFmpeg profile.
 */
#include "decode.h"
#include "internal.h"
#include "h264_parse.h"
#include "hevc/parse.h"
#include "libavutil/imgutils.h"
#include "koma_mf.h"

/* Preserve more specific stream metadata than an MFT default (e.g. sRGB,
 * rather than generic BT.709 on both SD and HD output types). */
static void apply_vui(AVCodecContext *avctx, const H2645VUI *vui)
{
    if (vui->aspect_ratio_info_present_flag && !avctx->sample_aspect_ratio.num)
        avctx->sample_aspect_ratio = vui->sar;
    if (vui->chroma_loc_info_present_flag)
        avctx->chroma_sample_location = vui->chroma_location;
    if (vui->video_signal_type_present_flag)
        avctx->color_range = vui->video_full_range_flag ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
    if (vui->colour_description_present_flag) {
        if (vui->colour_primaries != AVCOL_PRI_UNSPECIFIED)
            avctx->color_primaries = vui->colour_primaries;
        if (vui->transfer_characteristics != AVCOL_TRC_UNSPECIFIED)
            avctx->color_trc = vui->transfer_characteristics;
        if (vui->matrix_coeffs != AVCOL_SPC_UNSPECIFIED)
            avctx->colorspace = vui->matrix_coeffs;
    }
}

/* MF needs the HEVC profile before negotiation. Reuse the same parameter
 * set readers as FFmpeg's parsers for avcC, hvcC and Annex B extradata. */
static int read_sequence(AVCodecContext *avctx, int *nal_length_size)
{
    int nalff = 0, length = 0, ret;

    if (!avctx->extradata_size)
        return 0;
    if (avctx->codec_id == AV_CODEC_ID_HEVC) {
        HEVCParamSets ps = { 0 };
        HEVCSEI sei = { 0 };
        ret = ff_hevc_decode_extradata(avctx->extradata, avctx->extradata_size,
                                       &ps, &sei, &nalff, &length,
                                       avctx->err_recognition, 1, avctx);
        for (int i = 0; ret >= 0 && i < HEVC_MAX_SPS_COUNT; i++) {
            const HEVCSPS *s = ps.sps_list[i];
            if (!s)
                continue;
            avctx->profile = s->ptl.general_ptl.profile_idc;
            avctx->level = s->ptl.general_ptl.level_idc;
            avctx->bits_per_raw_sample = s->bit_depth;
            if (s->vui_present)
                apply_vui(avctx, &s->vui.common);
            break;
        }
        if (ret >= 0)
            ret = ff_h2645_sei_to_context(avctx, &sei.common);
        ff_hevc_reset_sei(&sei);
        ff_hevc_ps_uninit(&ps);
    } else {
        H264ParamSets ps = { 0 };
        ret = ff_h264_decode_extradata(avctx->extradata, avctx->extradata_size,
                                       &ps, &nalff, &length, avctx->err_recognition, avctx);
        for (int i = 0; ret >= 0 && i < MAX_SPS_COUNT; i++) {
            const SPS *s = ps.sps_list[i];
            if (!s)
                continue;
            *nal_length_size = nalff ? length : 0;
            if (s->bitstream_restriction_flag)
                avctx->has_b_frames = FFMAX(avctx->has_b_frames, s->num_reorder_frames);
            else if (s->profile_idc != AV_PROFILE_H264_BASELINE)
                *nal_length_size = 0; /* reorder status unknown, refuse partial copy */
            avctx->profile = ff_h264_get_profile(s);
            avctx->level = s->level_idc;
            avctx->bits_per_raw_sample = s->bit_depth_luma;
            if (s->vui_parameters_present_flag)
                apply_vui(avctx, &s->vui);
            break;
        }
        ff_h264_ps_uninit(&ps);
    }
    return ret;
}

static int main10(const AVCodecContext *avctx)
{
    return avctx->codec_id == AV_CODEC_ID_HEVC &&
           (avctx->profile == AV_PROFILE_HEVC_MAIN_10 || avctx->bits_per_raw_sample == 10 ||
            avctx->pix_fmt == AV_PIX_FMT_YUV420P10LE || avctx->pix_fmt == AV_PIX_FMT_P010LE);
}

static int set_pair(IMFMediaType *type, REFGUID key, int high, int low)
{
    if (high > 0 && low > 0 &&
        FAILED(IMFMediaType_SetUINT64(type, key, ((UINT64)high << 32) | low)))
        return AVERROR_EXTERNAL;
    return 0;
}

int ff_koma_video_input(AVCodecContext *avctx, IMFMediaType *type, int *nal_length_size)
{
    int profile, ret = read_sequence(avctx, nal_length_size);
    if (ret < 0)
        return ret;
    /* libavformat exports context fields, including when input probing
     * completes before the transform returns its first decoded frame. */
    if (avctx->chroma_sample_location == AVCHROMA_LOC_UNSPECIFIED)
        avctx->chroma_sample_location = AVCHROMA_LOC_LEFT;
    profile = avctx->profile;
    if (avctx->codec_id == AV_CODEC_ID_H264) {
        if (avctx->bits_per_raw_sample > 8 ||
            (profile != AV_PROFILE_UNKNOWN && profile != AV_PROFILE_H264_BASELINE &&
             profile != AV_PROFILE_H264_CONSTRAINED_BASELINE &&
             profile != AV_PROFILE_H264_MAIN && profile != AV_PROFILE_H264_HIGH)) {
            av_log(avctx, AV_LOG_ERROR, "Windows AVC requires 8-bit Baseline, Main or High profile (no Hi10P)\n");
            return AVERROR_PATCHWELCOME;
        }
    } else {
        if (avctx->bits_per_raw_sample > 10 ||
            (profile != AV_PROFILE_UNKNOWN && profile != AV_PROFILE_HEVC_MAIN &&
             profile != AV_PROFILE_HEVC_MAIN_10)) {
            av_log(avctx, AV_LOG_ERROR, "Windows HEVC requires Main or Main 10 profile\n");
            return AVERROR_PATCHWELCOME;
        }
        if (main10(avctx))
            profile = AV_PROFILE_HEVC_MAIN_10;
        if (profile != AV_PROFILE_UNKNOWN &&
            FAILED(IMFMediaType_SetUINT32(type, &MF_MT_MPEG2_PROFILE, profile)))
            return AVERROR_EXTERNAL;
    }
    if (avctx->width && avctx->height &&
        av_image_check_size2(avctx->width, avctx->height, avctx->max_pixels,
                             AV_PIX_FMT_NONE, 0, avctx) < 0)
        return AVERROR_INVALIDDATA;
    if (set_pair(type, &MF_MT_FRAME_SIZE, avctx->width, avctx->height) < 0 ||
        set_pair(type, &MF_MT_FRAME_RATE, avctx->framerate.num, avctx->framerate.den) < 0 ||
        set_pair(type, &MF_MT_PIXEL_ASPECT_RATIO, avctx->sample_aspect_ratio.num,
                 avctx->sample_aspect_ratio.den) < 0 ||
        FAILED(IMFMediaType_SetUINT32(type, &MF_MT_INTERLACE_MODE,
                                      MFVideoInterlace_MixedInterlaceOrProgressive)))
        return AVERROR_EXTERNAL;
    return 0;
}

int ff_koma_video_output(AVCodecContext *avctx, IMFMediaType *type)
{
    GUID subtype;
    const GUID *wanted = main10(avctx) ? &MFVideoFormat_P010 : &MFVideoFormat_NV12;
    if (FAILED(IMFMediaType_GetGUID(type, &MF_MT_SUBTYPE, &subtype)) ||
        !IsEqualGUID(&subtype, wanted))
        return AVERROR(ENOSYS);
    return 0;
}

static void output_metadata(IMFMediaType *type, AVFrame *frame)
{
    UINT32 value;
    UINT64 ratio;
    if (!frame->sample_aspect_ratio.num &&
        SUCCEEDED(IMFMediaType_GetUINT64(type, &MF_MT_PIXEL_ASPECT_RATIO, &ratio))) {
        AVRational sar = { (int)(ratio >> 32), (int)ratio };
        if (sar.num > 0 && sar.den > 0 && av_image_check_sar(frame->width, frame->height, sar) >= 0)
            frame->sample_aspect_ratio = sar;
    }
    if (frame->color_range == AVCOL_RANGE_UNSPECIFIED &&
        SUCCEEDED(IMFMediaType_GetUINT32(type, &MF_MT_VIDEO_NOMINAL_RANGE, &value))) {
        if (value == MFNominalRange_0_255)
            frame->color_range = AVCOL_RANGE_JPEG;
        else if (value == MFNominalRange_16_235)
            frame->color_range = AVCOL_RANGE_MPEG;
    }
    if (frame->colorspace == AVCOL_SPC_UNSPECIFIED &&
        SUCCEEDED(IMFMediaType_GetUINT32(type, &MF_MT_YUV_MATRIX, &value))) {
        switch (value) {
        case MFVideoTransferMatrix_BT709: frame->colorspace = AVCOL_SPC_BT709; break;
        case MFVideoTransferMatrix_BT601: frame->colorspace = AVCOL_SPC_SMPTE170M; break;
        case MFVideoTransferMatrix_BT2020_10: frame->colorspace = AVCOL_SPC_BT2020_NCL; break;
        }
    }
    if (frame->color_primaries == AVCOL_PRI_UNSPECIFIED &&
        SUCCEEDED(IMFMediaType_GetUINT32(type, &MF_MT_VIDEO_PRIMARIES, &value))) {
        switch (value) {
        case MFVideoPrimaries_BT709: frame->color_primaries = AVCOL_PRI_BT709; break;
        case MFVideoPrimaries_BT2020: frame->color_primaries = AVCOL_PRI_BT2020; break;
        case MFVideoPrimaries_SMPTE170M: frame->color_primaries = AVCOL_PRI_SMPTE170M; break;
        }
    }
    if (frame->color_trc == AVCOL_TRC_UNSPECIFIED &&
        SUCCEEDED(IMFMediaType_GetUINT32(type, &MF_MT_TRANSFER_FUNCTION, &value))) {
        switch (value) {
        case MFVideoTransFunc_sRGB: frame->color_trc = AVCOL_TRC_IEC61966_2_1; break;
        case MFVideoTransFunc_709: frame->color_trc = AVCOL_TRC_BT709; break;
        case MFVideoTransFunc_2084: frame->color_trc = AVCOL_TRC_SMPTE2084; break;
        case MFVideoTransFunc_HLG: frame->color_trc = AVCOL_TRC_ARIB_STD_B67; break;
        }
    }
    if (frame->chroma_location == AVCHROMA_LOC_UNSPECIFIED)
        frame->chroma_location = AVCHROMA_LOC_LEFT; /* AVC and HEVC 4:2:0 default */
}

int ff_koma_video_copy(AVCodecContext *avctx, IMFMediaType *type, IMFSample *sample,
                       AVFrame *frame)
{
    const int bytes = main10(avctx) ? 2 : 1;
    UINT64 size;
    UINT32 stride, actual;
    int width, height, left = 0, top = 0, ret;
    MFVideoArea area = {0};
    IMFMediaBuffer *buffer = NULL;
    DWORD capacity, length;
    BYTE *data;
    HRESULT hr;

    if (FAILED(IMFMediaType_GetUINT64(type, &MF_MT_FRAME_SIZE, &size)))
        return AVERROR_INVALIDDATA;
    width = size >> 32;
    height = (UINT32)size;
    if (width <= 0 || height <= 0 ||
        av_image_check_size2(width, height, avctx->max_pixels, AV_PIX_FMT_NONE, 0, avctx) < 0)
        return AVERROR_INVALIDDATA;
    if (FAILED(IMFMediaType_GetUINT32(type, &MF_MT_DEFAULT_STRIDE, &stride)))
        stride = FFALIGN(width, 2) * bytes;
    if (stride > INT_MAX || stride < FFALIGN(width, 2) * bytes)
        return AVERROR_INVALIDDATA;

    /* MF may report coded dimensions with a smaller visible aperture.
     * The chroma base follows all coded luma rows, including bottom padding. */
    hr = IMFMediaType_GetBlob(type, &MF_MT_MINIMUM_DISPLAY_APERTURE,
                              (UINT8 *)&area, sizeof(area), &actual);
    if (hr == MF_E_ATTRIBUTENOTFOUND)
        hr = IMFMediaType_GetBlob(type, &MF_MT_GEOMETRIC_APERTURE,
                                  (UINT8 *)&area, sizeof(area), &actual);
    if (SUCCEEDED(hr)) {
        left = area.OffsetX.value;
        top = area.OffsetY.value;
        if (actual != sizeof(area) || left < 0 || top < 0 ||
            (left | top) & 1 || area.OffsetX.fract || area.OffsetY.fract ||
            area.Area.cx <= 0 || area.Area.cy <= 0 ||
            area.Area.cx > width - left || area.Area.cy > height - top)
            return AVERROR_INVALIDDATA;
        frame->width = area.Area.cx;
        frame->height = area.Area.cy;
    } else if (hr == MF_E_ATTRIBUTENOTFOUND) {
        frame->width = width;
        frame->height = height;
    } else {
        return AVERROR_EXTERNAL;
    }

    /* The synchronous CPU path uses IMFMediaBuffer::Lock's contiguous
     * representation. Never retain a native sample after the checked copy. */
    if (FAILED(IMFSample_ConvertToContiguousBuffer(sample, &buffer)))
        return AVERROR_EXTERNAL;
    if (FAILED(IMFMediaBuffer_Lock(buffer, &data, &capacity, &length))) {
        IMFMediaBuffer_Release(buffer);
        return AVERROR_EXTERNAL;
    }
    ret = AVERROR_INVALIDDATA;
    if (!data || length > capacity ||
        (uint64_t)stride * (height + AV_CEIL_RSHIFT(height, 1)) > length)
        goto done;
    avctx->pix_fmt = bytes == 2 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    ret = ff_set_dimensions(avctx, frame->width, frame->height);
    if (ret < 0)
        goto done;
    ret = ff_get_buffer(avctx, frame, 0);
    if (ret < 0)
        goto done;
    av_image_copy_plane(frame->data[0], frame->linesize[0],
                        data + (size_t)top * stride + left * bytes, stride,
                        frame->width * bytes, frame->height);
    av_image_copy_plane(frame->data[1], frame->linesize[1],
                        data + ((size_t)height + top / 2) * stride + left * bytes, stride,
                        FFALIGN(frame->width, 2) * bytes, AV_CEIL_RSHIFT(frame->height, 1));
    output_metadata(type, frame);
done:
    hr = IMFMediaBuffer_Unlock(buffer);
    IMFMediaBuffer_Release(buffer);
    return FAILED(hr) ? AVERROR_EXTERNAL : ret;
}
