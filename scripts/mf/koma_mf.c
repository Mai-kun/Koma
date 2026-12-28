/* SPDX-License-Identifier: GPL-3.0-only
 * Synchronous Media Foundation decoders for Koma's Windows libavcodec.
 * The existing demuxer, packet filters, send/receive API and clock stay in use.
 */
/* FFmpeg's generic MinGW target defaults to Windows 7. The public Koma
 * baseline is Windows 10 and the process-safe MTA API requires Windows 8. */
#if !defined(_WIN32_WINNT) || _WIN32_WINNT < 0x0602
#undef _WIN32_WINNT
#define _WIN32_WINNT 0x0602
#endif
#if !defined(NTDDI_VERSION) || NTDDI_VERSION < 0x06020000
#undef NTDDI_VERSION
#define NTDDI_VERSION 0x06020000
#endif
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include "koma_mf.h"
#include "codec_internal.h"
#include "decode.h"
#include "libavutil/opt.h"

#define MF_TICKS ((AVRational){1, 10000000})

/* Preserve the packet's exact time base, duration, skip-sample side data and
 * opaque reference through decoder delay. Never retain compressed payloads.
 * The reorder window exceeds the H.264 and HEVC decoded picture buffers. */
typedef struct Pending {
    AVPacket props;
    int64_t time;
} Pending;

typedef struct KomaMF {
    const AVClass *class;
    int nal_length_size;
    CO_MTA_USAGE_COOKIE apartment;
    HMODULE library;
    __typeof__(&MFStartup) startup;
    __typeof__(&MFShutdown) shutdown;
    __typeof__(&MFTEnumEx) enumerate;
    __typeof__(&MFCreateMediaType) create_type;
    __typeof__(&MFCreateSample) create_sample;
    __typeof__(&MFCreateAlignedMemoryBuffer) create_buffer;
    int started;
    IMFActivate *activation;
    IMFTransform *decoder;
    IMFMediaType *output;
    DWORD input_id, output_id;
    MFT_INPUT_STREAM_INFO input_info;
    MFT_OUTPUT_STREAM_INFO output_info;
    int first, need_input, draining, failed;
    Pending pending[64];
    int count;
} KomaMF;

static int failure(AVCodecContext *avctx, const char *operation, HRESULT hr)
{
    av_log(avctx, AV_LOG_ERROR, "Media Foundation %s failed (0x%08lx)\n",
           operation, (unsigned long)hr);
    return AVERROR_EXTERNAL;
}

static AVRational time_base(const AVCodecContext *avctx)
{
    return avctx->pkt_timebase.num > 0 && avctx->pkt_timebase.den > 0
         ? avctx->pkt_timebase : MF_TICKS;
}

static const GUID *subtype(const AVCodecContext *avctx)
{
    switch (avctx->codec_id) {
    case AV_CODEC_ID_H264: return &MFVideoFormat_H264;
    case AV_CODEC_ID_HEVC: return &MFVideoFormat_HEVC;
    default:               return &MFAudioFormat_AAC;
    }
}

static int open_decoder(AVCodecContext *avctx, const AVPacket *pkt);

static int init(AVCodecContext *avctx)
{
    KomaMF *s = avctx->priv_data;
    HRESULT hr;
    /* A codec context can be opened, used and closed on different workers.
     * Unlike CoInitializeEx, the MTA usage cookie may be released elsewhere. */
    hr = CoIncrementMTAUsage(&s->apartment);
    if (FAILED(hr))
        return failure(avctx, "MTA", hr);
    s->library = LoadLibraryExW(L"mfplat.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!s->library) {
        av_log(avctx, AV_LOG_ERROR, "Media Foundation unavailable. Check Windows Media Feature Pack.\n");
        return AVERROR(ENOSYS);
    }
#define LOAD(member, sym) do {                                                 \
    s->member = (__typeof__(s->member))GetProcAddress(s->library, #sym);       \
    if (!s->member)                                                           \
        return AVERROR(ENOSYS);                                               \
} while (0)
    LOAD(startup, MFStartup);
    LOAD(shutdown, MFShutdown);
    LOAD(enumerate, MFTEnumEx);
    LOAD(create_type, MFCreateMediaType);
    LOAD(create_sample, MFCreateSample);
    LOAD(create_buffer, MFCreateAlignedMemoryBuffer);
#undef LOAD
    hr = s->startup(MF_VERSION, MFSTARTUP_LITE);
    if (FAILED(hr))
        return failure(avctx, "startup", hr);
    s->started = s->first = s->need_input = 1;
    if (avctx->codec_type == AVMEDIA_TYPE_AUDIO) {
        /* Negotiate the actual speaker mask and SBR output rate before
         * callers configure a resampler. ADTS needs its first packet. */
        if (avctx->extradata_size > 0)
            return open_decoder(avctx, &(AVPacket){ 0 });
        avctx->sample_fmt = AV_SAMPLE_FMT_FLT;
    } else if (avctx->width > 0 && avctx->height > 0 && avctx->extradata_size > 0)
        return open_decoder(avctx, NULL);
    return 0;
}

static void release_decoder(KomaMF *s)
{
    if (s->output) {
        IMFMediaType_Release(s->output);
        s->output = NULL;
    }
    if (s->decoder) {
        IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        IMFTransform_Release(s->decoder);
        s->decoder = NULL;
    }
    if (s->activation) {
        IMFActivate_ShutdownObject(s->activation);
        IMFActivate_Release(s->activation);
        s->activation = NULL;
    }
}

static void clear_pending(KomaMF *s)
{
    while (s->count)
        av_packet_unref(&s->pending[--s->count].props);
}

static int close_decoder(AVCodecContext *avctx)
{
    KomaMF *s = avctx->priv_data;
    clear_pending(s);
    release_decoder(s);
    if (s->started)
        s->shutdown();
    if (s->library)
        FreeLibrary(s->library);
    if (s->apartment)
        CoDecrementMTAUsage(s->apartment);
    return 0;
}

static void flush(AVCodecContext *avctx)
{
    KomaMF *s = avctx->priv_data;
    clear_pending(s);
    if (s->decoder) {
        HRESULT hr = IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_COMMAND_FLUSH, 0);
        if (SUCCEEDED(hr))
            hr = IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        if (FAILED(hr) || s->failed)
            release_decoder(s);
    }
    s->first = s->need_input = 1;
    s->draining = s->failed = 0;
}

static int negotiate_output(AVCodecContext *avctx)
{
    KomaMF *s = avctx->priv_data;
    HRESULT hr;
    for (DWORD i = 0; i < 128; i++) {
        IMFMediaType *type = NULL;
        int ret;
        hr = IMFTransform_GetOutputAvailableType(s->decoder, s->output_id, i, &type);
        if (FAILED(hr))
            break;
        ret = avctx->codec_type == AVMEDIA_TYPE_VIDEO ? ff_koma_video_output(avctx, type)
                                                     : ff_koma_audio_output(avctx, type);
        if (ret >= 0 && SUCCEEDED(IMFTransform_SetOutputType(s->decoder, s->output_id, type, 0))) {
            if (s->output)
                IMFMediaType_Release(s->output);
            s->output = type;
            hr = IMFTransform_GetOutputStreamInfo(s->decoder, s->output_id, &s->output_info);
            return FAILED(hr) ? failure(avctx, "output stream", hr) : 0;
        }
        IMFMediaType_Release(type);
    }
    av_log(avctx, AV_LOG_ERROR, "No compatible Media Foundation output type.\n");
    return AVERROR(ENOSYS);
}

static int try_transform(AVCodecContext *avctx, IMFActivate *activation, IMFMediaType *input)
{
    KomaMF *s = avctx->priv_data;
    DWORD n, m;
    int ret;
    HRESULT hr = IMFActivate_ActivateObject(activation, &IID_IMFTransform, (void **)&s->decoder);
    if (FAILED(hr))
        return failure(avctx, "activation", hr);
    s->activation = activation;
    IMFActivate_AddRef(activation);
    hr = IMFTransform_GetStreamCount(s->decoder, &n, &m);
    if (FAILED(hr) || n != 1 || m != 1)
        return AVERROR(ENOSYS);
    hr = IMFTransform_GetStreamIDs(s->decoder, 1, &s->input_id, 1, &s->output_id);
    if (hr == E_NOTIMPL)
        s->input_id = s->output_id = 0;
    else if (FAILED(hr))
        return failure(avctx, "stream IDs", hr);
    hr = IMFTransform_SetInputType(s->decoder, s->input_id, input, 0);
    if (FAILED(hr))
        return failure(avctx, "input format", hr);
    ret = negotiate_output(avctx);
    if (ret < 0)
        return ret;
    hr = IMFTransform_GetInputStreamInfo(s->decoder, s->input_id, &s->input_info);
    if (SUCCEEDED(hr))
        hr = IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    if (SUCCEEDED(hr))
        hr = IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    return FAILED(hr) ? failure(avctx, "start stream", hr) : 0;
}

static int open_decoder(AVCodecContext *avctx, const AVPacket *pkt)
{
    KomaMF *s = avctx->priv_data;
    const int video = avctx->codec_type == AVMEDIA_TYPE_VIDEO;
    MFT_REGISTER_TYPE_INFO info = { video ? MFMediaType_Video : MFMediaType_Audio, *subtype(avctx) };
    IMFMediaType *input = NULL;
    IMFActivate **list = NULL;
    UINT32 count = 0;
    int ret;
    HRESULT hr = s->create_type(&input);
    if (FAILED(hr))
        return failure(avctx, "create input", hr);
    hr = IMFMediaType_SetGUID(input, &MF_MT_MAJOR_TYPE, &info.guidMajorType);
    if (SUCCEEDED(hr))
        hr = IMFMediaType_SetGUID(input, &MF_MT_SUBTYPE, &info.guidSubtype);
    if (FAILED(hr)) {
        ret = failure(avctx, "input subtype", hr);
        goto done;
    }
    ret = video ? ff_koma_video_input(avctx, input, &s->nal_length_size) : ff_koma_audio_input(avctx, input, pkt);
    if (ret < 0)
        goto done;
    /* Synchronous system transforms only. No asynchronous callbacks, hardware
     * transform flags, DXGI manager or GPU surface lifetime in this bridge. */
    hr = s->enumerate(video ? MFT_CATEGORY_VIDEO_DECODER : MFT_CATEGORY_AUDIO_DECODER,
                      MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                      &info, NULL, &list, &count);
    if (FAILED(hr)) {
        ret = failure(avctx, "enumeration", hr);
        goto done;
    }
    ret = AVERROR_DECODER_NOT_FOUND;
    for (UINT32 i = 0; i < count; i++) {
        ret = try_transform(avctx, list[i], input);
        if (ret >= 0)
            break;
        release_decoder(s);
    }
    for (UINT32 i = 0; i < count; i++)
        IMFActivate_Release(list[i]);
    CoTaskMemFree(list);
    if (!count)
        av_log(avctx, AV_LOG_ERROR, "No installed Media Foundation decoder for %s.\n",
               avcodec_get_name(avctx->codec_id));
done:
    IMFMediaType_Release(input);
    return ret;
}

static HRESULT make_sample(KomaMF *s, const uint8_t *src, DWORD size, DWORD alignment,
                           IMFSample **sample)
{
    IMFMediaBuffer *buffer = NULL;
    BYTE *data;
    HRESULT hr;
    *sample = NULL;
    if (!size || size > (512U << 20))
        return E_INVALIDARG;
    alignment = FFMAX(alignment, 16);
    hr = s->create_buffer(size, alignment - 1, &buffer);
    if (FAILED(hr))
        return hr;
    if (src) {
        hr = IMFMediaBuffer_Lock(buffer, &data, NULL, NULL);
        if (SUCCEEDED(hr)) {
            memcpy(data, src, size);
            hr = IMFMediaBuffer_Unlock(buffer);
        }
        if (SUCCEEDED(hr))
            hr = IMFMediaBuffer_SetCurrentLength(buffer, size);
    }
    if (SUCCEEDED(hr))
        hr = s->create_sample(sample);
    if (SUCCEEDED(hr))
        hr = IMFSample_AddBuffer(*sample, buffer);
    IMFMediaBuffer_Release(buffer);
    if (FAILED(hr) && *sample) {
        IMFSample_Release(*sample);
        *sample = NULL;
    }
    return hr;
}

static int send_packet(AVCodecContext *avctx, AVPacket *pkt)
{
    KomaMF *s = avctx->priv_data;
    IMFSample *sample;
    HRESULT hr;
    Pending *entry;
    int64_t pts = pkt->pts == AV_NOPTS_VALUE ? pkt->dts : pkt->pts;
    int ret;
    size_t size;
    const uint8_t *config = av_packet_get_side_data(pkt, AV_PKT_DATA_NEW_EXTRADATA, &size);
    if (config && avctx->codec_id != AV_CODEC_ID_H264 &&
        (size != avctx->extradata_size || memcmp(config, avctx->extradata, size))) {
        av_log(avctx, AV_LOG_ERROR, "Midstream codec configuration change is unsupported\n");
        return AVERROR_PATCHWELCOME;
    }
    if (!s->decoder && (ret = open_decoder(avctx, pkt)) < 0)
        return ret;
    if (s->count == FF_ARRAY_ELEMS(s->pending))
        return AVERROR_INVALIDDATA;
    entry = &s->pending[s->count];
    entry->time = pts == AV_NOPTS_VALUE ? AV_NOPTS_VALUE
                                        : av_rescale_q(pts, time_base(avctx), MF_TICKS);
    hr = make_sample(s, pkt->data, pkt->size, s->input_info.cbAlignment, &sample);
    if (SUCCEEDED(hr) && entry->time != AV_NOPTS_VALUE)
        hr = IMFSample_SetSampleTime(sample, entry->time);
    if (SUCCEEDED(hr) && pkt->duration > 0)
        hr = IMFSample_SetSampleDuration(sample, av_rescale_q(pkt->duration, time_base(avctx), MF_TICKS));
    if (SUCCEEDED(hr) && s->first)
        hr = IMFSample_SetUINT32(sample, &MFSampleExtension_Discontinuity, TRUE);
    if (SUCCEEDED(hr) && (pkt->flags & AV_PKT_FLAG_KEY))
        hr = IMFSample_SetUINT32(sample, &MFSampleExtension_CleanPoint, TRUE);
    if (SUCCEEDED(hr))
        hr = IMFTransform_ProcessInput(s->decoder, s->input_id, sample, 0);
    if (sample)
        IMFSample_Release(sample);
    if (FAILED(hr))
        return failure(avctx, "input sample", hr);
    /* Move rather than duplicate side data. The transform already received
     * its own compressed sample, so drop the packet bytes immediately. */
    av_packet_move_ref(&entry->props, pkt);
    av_buffer_unref(&entry->props.buf);
    entry->props.data = NULL;
    entry->props.size = 0;
    s->count++;
    s->first = s->need_input = 0;
    return 0;
}

static int frame_props(AVCodecContext *avctx, AVFrame *frame, IMFSample *sample)
{
    KomaMF *s = avctx->priv_data;
    LONGLONG time;
    int index = 0;
    /* Audio is FIFO. Video may reorder frames, so only restore metadata
     * from an exact timestamp match or a packet without a timestamp. */
    if (avctx->codec_type == AVMEDIA_TYPE_VIDEO && s->count &&
        SUCCEEDED(IMFSample_GetSampleTime(sample, &time))) {
        int untimed = -1;
        while (index < s->count && s->pending[index].time != time) {
            if (untimed < 0 && s->pending[index].time == AV_NOPTS_VALUE)
                untimed = index;
            index++;
        }
        if (index == s->count) {
            if (untimed < 0) {
                av_log(avctx, AV_LOG_ERROR, "Unmatched Media Foundation presentation timestamp\n");
                return AVERROR_INVALIDDATA;
            }
            index = untimed;
        }
    }
    if (index < s->count) {
        AVPacket *pkt = &s->pending[index].props;
        int ret = ff_decode_frame_props_from_pkt(avctx, frame, pkt);
        if (pkt->pts == AV_NOPTS_VALUE)
            frame->pkt_dts = pkt->dts;
        if (pkt->flags & AV_PKT_FLAG_KEY)
            frame->flags |= AV_FRAME_FLAG_KEY;
        av_packet_unref(pkt);
        s->count--;
        memmove(&s->pending[index], &s->pending[index + 1], (s->count - index) * sizeof(Pending));
        memset(&s->pending[s->count], 0, sizeof(Pending));
        return ret;
    }
    if (SUCCEEDED(IMFSample_GetSampleTime(sample, &time)))
        frame->pts = av_rescale_q(time, MF_TICKS, time_base(avctx));
    if (SUCCEEDED(IMFSample_GetSampleDuration(sample, &time)))
        frame->duration = av_rescale_q(time, MF_TICKS, time_base(avctx));
    return 0;
}

static int receive(AVCodecContext *avctx, AVFrame *frame)
{
    KomaMF *s = avctx->priv_data;
    int changes = 0, ret;
    for (;;) {
        MFT_OUTPUT_DATA_BUFFER out = { .dwStreamID = s->output_id };
        HRESULT hr;
        DWORD status;
        if (s->need_input) {
            AVPacket pkt = { 0 };
            ret = ff_decode_get_packet(avctx, &pkt);
            if (ret == AVERROR_EOF && s->decoder) {
                hr = IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_NOTIFY_END_OF_STREAM, s->input_id);
                if (SUCCEEDED(hr))
                    hr = IMFTransform_ProcessMessage(s->decoder, MFT_MESSAGE_COMMAND_DRAIN, 0);
                if (FAILED(hr))
                    return failure(avctx, "drain", hr);
                s->draining = 1;
                s->need_input = 0;
            } else if (ret < 0) {
                return ret;
            } else {
                ret = send_packet(avctx, &pkt);
                av_packet_unref(&pkt);
                if (ret < 0)
                    return ret;
            }
            out.dwStreamID = s->output_id;
        }
        if (!(s->output_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
                                        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
            hr = make_sample(s, NULL, s->output_info.cbSize, s->output_info.cbAlignment, &out.pSample);
            if (FAILED(hr))
                return failure(avctx, "output allocation", hr);
        }
        hr = IMFTransform_ProcessOutput(s->decoder, 0, 1, &out, &status);
        if (out.pEvents)
            IMFCollection_Release(out.pEvents);
        if (SUCCEEDED(hr) && out.pSample &&
            (out.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) != MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE) {
            ret = avctx->codec_type == AVMEDIA_TYPE_VIDEO
                ? ff_koma_video_copy(avctx, s->output, out.pSample, frame)
                : ff_koma_audio_copy(avctx, s->output, out.pSample, frame);
            if (ret >= 0)
                ret = frame_props(avctx, frame, out.pSample);
            IMFSample_Release(out.pSample);
            if (ret < 0)
                av_frame_unref(frame);
            return ret;
        }
        if (out.pSample)
            IMFSample_Release(out.pSample);
        if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
            if (s->draining)
                return AVERROR_EOF;
            s->need_input = 1;
        } else if (hr == MF_E_TRANSFORM_STREAM_CHANGE && changes++ < 8) {
            ret = negotiate_output(avctx);
            if (ret < 0)
                return ret;
        } else {
            return failure(avctx, "output sample", hr);
        }
    }
}

static int receive_frame(AVCodecContext *avctx, AVFrame *frame)
{
    KomaMF *s = avctx->priv_data;
    int ret;
    if (s->failed)
        return s->failed;
    ret = receive(avctx, frame);
    if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF)
        s->failed = ret;
    return ret;
}

/* FFprobe reads this AVOption to validate length-prefixed copy cuts.
 * Expose the SPS reader's actual avcC result, never infer from a file tag. */
static const AVOption h264_options[] = {
    { "nal_length_size", "NAL length field size", offsetof(KomaMF, nal_length_size),
      AV_OPT_TYPE_INT, { .i64 = 0 }, 0, 4,
      AV_OPT_FLAG_EXPORT | AV_OPT_FLAG_READONLY | AV_OPT_FLAG_VIDEO_PARAM },
    { NULL }
};

static const AVClass h264_class = {
    .class_name = "h264_koma",
    .item_name  = av_default_item_name,
    .option     = h264_options,
    .version    = LIBAVUTIL_VERSION_INT,
};

#define KOMA_DECODER(codec, id_, kind, filter)                                        \
const FFCodec ff_##codec##_koma_decoder = {                                          \
    .p.name          = #codec "_koma",                                                \
    CODEC_LONG_NAME(#id_ " via installed Windows Media Foundation"),                   \
    .p.type          = AVMEDIA_TYPE_##kind,                                           \
    .p.id            = AV_CODEC_ID_##id_,                                             \
    .p.wrapper_name  = "koma_mf",                                                     \
    .p.priv_class    = AV_CODEC_ID_##id_ == AV_CODEC_ID_H264 ? &h264_class : NULL,   \
    .priv_data_size  = sizeof(KomaMF),                                                \
    .p.capabilities  = AV_CODEC_CAP_DELAY | AV_CODEC_CAP_DR1 |                       \
                       (AVMEDIA_TYPE_##kind == AVMEDIA_TYPE_AUDIO                     \
                        ? AV_CODEC_CAP_CHANNEL_CONF : 0),                             \
    .caps_internal   = FF_CODEC_CAP_INIT_CLEANUP | FF_CODEC_CAP_SETS_FRAME_PROPS,    \
    .init            = init,                                                         \
    .close           = close_decoder,                                                \
    .flush           = flush,                                                        \
    .bsfs            = filter,                                                       \
    FF_CODEC_RECEIVE_FRAME_CB(receive_frame),                                        \
}

KOMA_DECODER(h264, H264, VIDEO, "h264_mp4toannexb");
KOMA_DECODER(hevc, HEVC, VIDEO, "hevc_mp4toannexb");
KOMA_DECODER(aac, AAC, AUDIO, NULL);
