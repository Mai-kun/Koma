/* SPDX-License-Identifier: GPL-3.0-only
 * Windows system decoders for Koma's controlled FFmpeg builds. */
#ifndef AVCODEC_KOMA_MF_H
#define AVCODEC_KOMA_MF_H
#define COBJMACROS
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include "avcodec.h"

int ff_koma_video_input(AVCodecContext *avctx, IMFMediaType *type, int *nal_length_size);
int ff_koma_video_output(AVCodecContext *avctx, IMFMediaType *type);
int ff_koma_video_copy(AVCodecContext *avctx, IMFMediaType *type, IMFSample *sample, AVFrame *frame);
int ff_koma_audio_input(AVCodecContext *avctx, IMFMediaType *type, const AVPacket *pkt);
int ff_koma_audio_output(AVCodecContext *avctx, IMFMediaType *type);
int ff_koma_audio_copy(AVCodecContext *avctx, IMFMediaType *type, IMFSample *sample, AVFrame *frame);

#endif
