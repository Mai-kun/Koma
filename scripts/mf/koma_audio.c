/* SPDX-License-Identifier: GPL-3.0-only
 * Packed PCM bridge from the installed Windows AAC decoder to libavcodec.
 */
#include "koma_mf.h"
#include "adts_header.h"
#include "decode.h"
#include "mpeg4audio.h"
#include "libavutil/intreadwrite.h"
#include "libavutil/mem.h"

int ff_koma_audio_input(AVCodecContext *avctx, IMFMediaType *type,
                        const AVPacket *pkt)
{
    /* MF_MT_USER_DATA starts at wPayloadType in HEAACWAVEINFO, after
     * WAVEFORMATEX. All reserved fields must be zero. Append unmodified
     * AudioSpecificConfig for raw access units. ADTS stays self-framed. */
    enum { HEADER = 12 };
    size_t size = 0;
    const uint8_t *asc = av_packet_get_side_data(pkt, AV_PKT_DATA_NEW_EXTRADATA, &size);
    uint8_t *info;
    HRESULT hr;
    int channels, rate, profile = AV_PROFILE_AAC_LOW;

    if (!asc && avctx->extradata_size > 0) {
        asc = avctx->extradata;
        size = avctx->extradata_size;
    }
    if (size) {
        MPEG4AudioConfig config = { 0 };
        int bits;
        if (!asc || size < 2 || size > UINT16_MAX - HEADER)
            return AVERROR_INVALIDDATA;
        bits = avpriv_mpeg4audio_get_config2(&config, asc, (int)size, 1, avctx);
        if (bits < 0 || bits + 3 > (int)size * 8)
            return AVERROR_INVALIDDATA;
        /* GASpecificConfig.frameLengthFlag selects unsupported 960-sample LC. */
        if (config.object_type != AOT_AAC_LC ||
            (asc[bits / 8] & (0x80 >> (bits % 8)))) {
            av_log(avctx, AV_LOG_ERROR, "Windows AAC requires a 1024-sample AAC-LC core.\n");
            return AVERROR_PATCHWELCOME;
        }
        channels = config.channels;
        rate = config.sample_rate;
        if (config.sbr == 1)
            profile = config.ps == 1 ? AV_PROFILE_AAC_HE_V2 : AV_PROFILE_AAC_HE;
    } else {
        AACADTSHeaderInfo adts;
        if (pkt->size < AV_AAC_ADTS_HEADER_SIZE ||
            ff_adts_header_parse_buf(pkt->data, &adts) < 0 ||
            adts.frame_length != pkt->size)
            return AVERROR_INVALIDDATA;
        if (adts.num_aac_frames != 1 || adts.object_type != AOT_AAC_LC) {
            av_log(avctx, AV_LOG_ERROR, "Windows AAC requires one LC block per ADTS frame.\n");
            return AVERROR_PATCHWELCOME;
        }
        channels = ff_mpeg4audio_channels[adts.chan_config];
        rate = adts.sample_rate;
        /* The MFT can accept several inputs before producing PCM. The
         * demuxer stops probing as soon as the layout and rate are set.
         * Advertise the known LC block duration before this happens. */
        avctx->frame_size = 1024;
        avctx->sample_rate = rate;
    }
    /* The MFT requires core values before SBR and parametric stereo. */
    if (channels < 1 || channels > 6 || rate < 8000 || rate > 48000) {
        av_log(avctx, AV_LOG_ERROR, "Unsupported Windows AAC layout or rate (%d channels, %d Hz).\n",
               channels, rate);
        return AVERROR_PATCHWELCOME;
    }
    avctx->profile = profile;
    if (FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_NUM_CHANNELS, channels)) ||
        FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)) ||
        FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16)) ||
        FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AAC_PAYLOAD_TYPE, !size)) ||
        FAILED(IMFMediaType_SetUINT32(type, &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xfe)))
        return AVERROR_EXTERNAL;
    info = av_mallocz(HEADER + size);
    if (!info)
        return AVERROR(ENOMEM);
    AV_WL16(info, !size);
    AV_WL16(info + 2, 0xfe);
    if (size)
        memcpy(info + HEADER, asc, size);
    hr = IMFMediaType_SetBlob(type, &MF_MT_USER_DATA, info, HEADER + size);
    av_free(info);
    return FAILED(hr) ? AVERROR_EXTERNAL : 0;
}

int ff_koma_audio_output(AVCodecContext *avctx, IMFMediaType *type)
{
    AVChannelLayout layout = { 0 };
    GUID subtype;
    UINT32 channels, rate, bits, mask = 0;

    if (FAILED(IMFMediaType_GetGUID(type, &MF_MT_SUBTYPE, &subtype)) ||
        !IsEqualGUID(&subtype, &MFAudioFormat_Float) ||
        FAILED(IMFMediaType_GetUINT32(type, &MF_MT_AUDIO_BITS_PER_SAMPLE, &bits)) ||
        bits != 32 ||
        FAILED(IMFMediaType_GetUINT32(type, &MF_MT_AUDIO_NUM_CHANNELS, &channels)) ||
        channels < 1 || channels > 6 ||
        FAILED(IMFMediaType_GetUINT32(type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, &rate)) ||
        rate < 8000 || rate > 48000)
        return AVERROR(EINVAL);

    /* Windows and AVChannelLayout share the low speaker-mask bits. Preserve
     * the decoder's multichannel order for Koma's existing resampler. */
    IMFMediaType_GetUINT32(type, &MF_MT_AUDIO_CHANNEL_MASK, &mask);
    if (!mask && channels <= 2)
        av_channel_layout_default(&layout, channels);
    else if (!mask || av_channel_layout_from_mask(&layout, mask) < 0 ||
             layout.nb_channels != channels)
        return AVERROR(EINVAL);
    av_channel_layout_uninit(&avctx->ch_layout);
    avctx->ch_layout = layout;
    avctx->sample_fmt = AV_SAMPLE_FMT_FLT;
    if (avctx->frame_size == 1024 && rate == 2 * avctx->sample_rate)
        avctx->frame_size = 2048;
    avctx->sample_rate = rate;
    return 0;
}

int ff_koma_audio_copy(AVCodecContext *avctx, IMFMediaType *type,
                       IMFSample *sample, AVFrame *frame)
{
    IMFMediaBuffer *buffer = NULL;
    BYTE *data = NULL;
    DWORD length, capacity;
    unsigned align = avctx->ch_layout.nb_channels * sizeof(float);
    int ret = AVERROR_INVALIDDATA;

    if (!align || FAILED(IMFSample_ConvertToContiguousBuffer(sample, &buffer)))
        return AVERROR_EXTERNAL;
    if (FAILED(IMFMediaBuffer_Lock(buffer, &data, &capacity, &length))) {
        IMFMediaBuffer_Release(buffer);
        return AVERROR_EXTERNAL;
    }
    if (data && length && length <= capacity && length % align == 0 &&
        length / align <= 8192) {
        /* libavformat uses the probed decoder frame size to assign ADTS
         * packet durations and seek timestamps. Include SBR expansion. */
        avctx->frame_size = frame->nb_samples = length / align;
        ret = ff_get_buffer(avctx, frame, 0);
        if (ret >= 0)
            memcpy(frame->data[0], data, length);
    }
    if (FAILED(IMFMediaBuffer_Unlock(buffer)) && ret >= 0)
        ret = AVERROR_EXTERNAL;
    IMFMediaBuffer_Release(buffer);
    return ret;
}
