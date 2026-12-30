//! Декодеры аудио: symphonia (flac, mp3, ogg/vorbis, wav, aac, alac, isomp4)
//! как основной бэкенд и FFmpeg как фолбэк для форматов, которые symphonia
//! не поддерживает (DTS, TrueHD, AC3, ...). Аудио, поддерживаемое symphonia,
//! FFmpeg НЕ декодируется и НЕ инициализируется (AGENT.md, инвариант 2) —
//! фолбэк активируется только после ошибки symphonia.
//!
//! Общий контракт — трейт [`AudioDecoder`]: выдаёт interleaved stereo f32 на
//! целевой частоте устройства (даунмикс N каналов + простой линейный
//! ресемплинг при несовпадении частот).

use std::path::{Path, PathBuf};

use ffmpeg_sys_next as av;
use symphonia::core::audio::{AudioSpec, ChannelLabel, Channels, Position};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder as SymphAudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardVisualKey, Visual};
use symphonia::core::units::{Time, TimeBase, Timestamp};

// Yield to the worker's command queue during long prerolls or runs of other tracks.
const DECODE_BUDGET: usize = 64;

/// Статус декодирования одного пакета.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeStatus {
    /// Пакет декодирован: `out_pcm` содержит interleaved stereo f32 на целевой
    /// частоте. При пропуске пакетов буфер может остаться пустым.
    Progress,
    /// Конец потока.
    Eof,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("неподдерживаемый аудиоформат: {0}")]
    UnsupportedFormat(String),
    #[error("symphonia: {0}")]
    Symphonia(String),
    #[error("ffmpeg: {0}")]
    Ffmpeg(String),
}

impl From<super::ffmpeg_lazy::AvError> for AudioError {
    fn from(err: super::ffmpeg_lazy::AvError) -> Self {
        Self::Ffmpeg(err.to_string())
    }
}

impl From<SymphError> for AudioError {
    fn from(err: SymphError) -> Self {
        match err {
            SymphError::Unsupported(reason) => Self::UnsupportedFormat(reason.into()),
            _ => Self::Symphonia(err.to_string()),
        }
    }
}

/// Характеристики аудиодорожки (для панели «ⓘ»): собираются декодером в
/// рабочем потоке при открытии трека.
#[derive(Debug, Clone, Default)]
pub struct TrackInfo {
    pub backend: &'static str,
    pub source_version: Option<crate::files::FileVersion>,
    /// Человекочитаемое имя кодека («FLAC», «AAC», «PCM S16LE», …).
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_us: Option<u64>,
    /// Битрейт из контейнера/декодера, бит/с (None — оценивается по файлу).
    pub bitrate_bps: Option<u64>,
    /// Глубина квантования (бит на сэмпл: 16, 24, 32), если известна.
    #[allow(dead_code)]
    pub bits_per_sample: Option<u32>,
    /// Размер файла, байт (0 — поток из видео-контейнера).
    pub file_size: u64,
    /// Теги (Название, Исполнитель, Альбом, Год, Трек, Жанр и др.).
    pub tags: Vec<(String, String)>,
}

impl TrackInfo {
    /// Получить значение тега по ключу.
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    pub fn title(&self) -> Option<&str> {
        self.tag("Название").or_else(|| self.tag("Title"))
    }

    pub fn artist(&self) -> Option<&str> {
        self.tag("Исполнитель").or_else(|| self.tag("Artist"))
    }

    pub fn album(&self) -> Option<&str> {
        self.tag("Альбом").or_else(|| self.tag("Album"))
    }

    #[allow(dead_code)]
    pub fn album_artist(&self) -> Option<&str> {
        self.tag("Исполнитель альбома")
            .or_else(|| self.tag("AlbumArtist"))
    }

    pub fn year(&self) -> Option<&str> {
        self.tag("Год")
            .or_else(|| self.tag("Date"))
            .or_else(|| self.tag("Year"))
    }

    /// Примерный битрейт, бит/с: явный из контейнера или оценка
    /// «размер файла / длительность».
    pub fn bitrate(&self) -> Option<u64> {
        if self.bitrate_bps.is_some_and(|b| b > 0) {
            return self.bitrate_bps;
        }
        let dur = self.duration_us?;
        (dur > 0 && self.file_size > 0)
            .then(|| self.file_size.saturating_mul(8).saturating_mul(1_000_000) / dur)
    }

    /// Бейдж формата для карточки аудио-режима (например: «FLAC · 24 bit · 96 kHz» / «MP3 · 320 kbps»).
    pub fn format_badge(&self) -> String {
        let mut parts = Vec::new();
        if !self.codec.is_empty() {
            parts.push(self.codec.clone());
        }
        if let Some(bits) = self.bits_per_sample {
            parts.push(format!("{bits} bit"));
        }
        if let Some(kbps) = self.bitrate().map(|b| (b + 500) / 1000)
            && kbps > 0
            && self.bits_per_sample.is_none()
        {
            parts.push(format!("{kbps} kbps"));
        }
        if self.sample_rate > 0 {
            if self.sample_rate.is_multiple_of(1000) {
                parts.push(format!("{} kHz", self.sample_rate / 1000));
            } else {
                parts.push(format!("{:.1} kHz", self.sample_rate as f64 / 1000.0));
            }
        }
        if parts.is_empty() {
            "Audio".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

/// Общий интерфейс аудиодекодера. Все реализаторы обязаны быть Send (живут в
/// выделенном потоке декодирования, инвариант AGENT.md №3).
pub trait AudioDecoder: Send {
    /// Only a native, verified, unresampled standard mono/stereo PCM source
    /// may join an existing output stream without a discontinuity.
    fn gapless_format(&self) -> Option<(u32, u16)> {
        None
    }
    /// Исходная частота потока (до ресемплинга).
    fn sample_rate(&self) -> u32;
    /// Исходное число каналов потока.
    fn channels(&self) -> u16;
    /// Длительность потока, мкс (если известна контейнеру).
    fn duration_us(&self) -> Option<u64>;
    /// Характеристики дорожки (кодек/теги/файл) — снимаются при открытии.
    fn track_info(&self) -> TrackInfo;
    /// Декодирует следующий пакет в `out_pcm` — interleaved stereo f32 на
    /// целевой частоте устройства (буфер очищается перед заполнением).
    fn decode_next_packet(&mut self, out_pcm: &mut Vec<f32>) -> Result<DecodeStatus, AudioError>;
    /// Перемотка на позицию `pos_us` (после seek декодер продолжает с позиции,
    /// не позже запрошенной).
    fn seek(&mut self, pos_us: u64) -> Result<(), AudioError>;
    /// Извлечь обложку (Cover Art), если она есть в метаданных. Вызывается
    /// один раз при старте трека.
    fn extract_cover_art(&mut self) -> Option<Vec<u8>>;
}

/// Открыть декодер для файла по расширению/содержимому.
///
/// Основной бэкенд — symphonia (FFmpeg не инициализируется: инвариант
/// AGENT.md №2). Если symphonia не смогла открыть файл (неподдерживаемый
/// контейнер или кодек — DTS, TrueHD, AC3, Opus в специфичном контейнере и
/// т.п.), декодер прозрачно подменяется на [`FfmpegAudioDecoder`].
pub fn open_decoder(path: &Path, target_rate: u32) -> Result<Box<dyn AudioDecoder>, AudioError> {
    match SymphoniaDecoder::open(path, target_rate) {
        Ok(d) => Ok(Box::new(d) as Box<dyn AudioDecoder>),
        Err(err @ AudioError::UnsupportedFormat(_)) => {
            tracing::debug!(
                target: "audio",
                path = %path.display(),
                error = %err,
                "symphonia не смогла открыть файл — фолбэк на FFmpeg"
            );
            FfmpegAudioDecoder::open(path, target_rate)
                .map(|d| Box::new(d) as Box<dyn AudioDecoder>)
        }
        Err(err) => Err(err),
    }
}

/// Простой линейный (first-order) ресемплинг стерео: интерполяция между
/// соседними кадрами с переносом состояния между пакетами (без щелчков на
/// стыках).
#[derive(Debug)]
struct LinearResampler {
    /// Position relative to the previous input frame, in units of 1/dst_rate.
    phase: u64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
    src_rate: u32,
    dst_rate: u32,
}

impl LinearResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            phase: 0,
            prev_l: 0.0,
            prev_r: 0.0,
            has_prev: false,
            src_rate,
            dst_rate,
        }
    }

    fn reset(&mut self) {
        self.phase = 0;
        self.has_prev = false;
    }

    /// Подать interleaved stereo на входной частоте; дописать выходные кадры
    /// на целевой частоте.
    fn push(&mut self, stereo: &[f32], out: &mut Vec<f32>) {
        if self.src_rate == self.dst_rate {
            out.extend_from_slice(stereo);
            return;
        }
        for [l, r] in stereo.as_chunks::<2>().0 {
            let (l, r) = (*l, *r);
            if !self.has_prev {
                self.prev_l = l;
                self.prev_r = r;
                self.has_prev = true;
                continue;
            }
            while self.phase < u64::from(self.dst_rate) {
                let t = self.phase as f32 / self.dst_rate as f32;
                out.push(self.prev_l + (l - self.prev_l) * t);
                out.push(self.prev_r + (r - self.prev_r) * t);
                self.phase += u64::from(self.src_rate);
            }
            self.phase -= u64::from(self.dst_rate);
            self.prev_l = l;
            self.prev_r = r;
        }
    }

    fn finish(&mut self, out: &mut Vec<f32>) {
        // Extend just the final sample interval, holding its last known value.
        if self.has_prev {
            self.push(&[self.prev_l, self.prev_r], out);
            self.reset();
        }
    }
}

fn pcm_sample(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

// Keep fronts at unity, center at -3 dB, surrounds at -6 dB on their own
// side. Omit the effects channel. For unlabeled streams retain the first
// pair and add half the average of the remaining channels to both sides.
fn speaker_gains(pos: Position) -> [f32; 2] {
    match pos {
        Position::FRONT_LEFT => [1.0, 0.0],
        Position::FRONT_RIGHT => [0.0, 1.0],
        Position::FRONT_CENTER => [std::f32::consts::FRAC_1_SQRT_2; 2],
        Position::LFE1 | Position::LFE2 => [0.0; 2],
        Position::REAR_LEFT
        | Position::SIDE_LEFT
        | Position::TOP_FRONT_LEFT
        | Position::TOP_REAR_LEFT
        | Position::TOP_SIDE_LEFT
        | Position::FRONT_LEFT_CENTER
        | Position::FRONT_LEFT_WIDE
        | Position::BOTTOM_FRONT_LEFT => [0.5, 0.0],
        Position::REAR_RIGHT
        | Position::SIDE_RIGHT
        | Position::TOP_FRONT_RIGHT
        | Position::TOP_REAR_RIGHT
        | Position::TOP_SIDE_RIGHT
        | Position::FRONT_RIGHT_CENTER
        | Position::FRONT_RIGHT_WIDE
        | Position::BOTTOM_FRONT_RIGHT => [0.0, 0.5],
        _ => [0.5; 2],
    }
}

fn downmix_to_stereo(interleaved: &[f32], channels: &Channels, out: &mut Vec<f32>) {
    out.clear();
    let n = channels.count();
    if n == 0 {
        return;
    }
    if n == 1 {
        for &s in interleaved {
            out.extend_from_slice(&[pcm_sample(s); 2]);
        }
        return;
    }
    if *channels == symphonia::core::audio::layouts::CHANNEL_LAYOUT_STEREO
        || matches!(channels, Channels::Discrete(2))
    {
        out.extend(interleaved.iter().copied().map(pcm_sample));
        return;
    }
    let discrete = |i| match i {
        0 => [1.0, 0.0],
        1 => [0.0, 1.0],
        _ => [0.5 / (n - 2) as f32; 2],
    };
    let gains: Vec<_> = match channels {
        Channels::Positioned(mask) => mask.iter().map(speaker_gains).collect(),
        Channels::Custom(labels) => labels
            .iter()
            .enumerate()
            .map(|(i, label)| match label {
                ChannelLabel::Positioned(pos) => speaker_gains(*pos),
                _ => discrete(i),
            })
            .collect(),
        _ => (0..n).map(discrete).collect(),
    };
    for frame in interleaved.chunks_exact(n) {
        let mut pair = [0.0; 2];
        for (&s, &[l, r]) in frame.iter().zip(&gains) {
            let s = pcm_sample(s);
            pair[0] += s * l;
            pair[1] += s * r;
        }
        out.extend(pair.map(pcm_sample));
    }
}

/// Человекочитаемое имя кодека symphonia (по коду FourCC AudioCodecId).
fn codec_name(codec: symphonia::core::codecs::audio::AudioCodecId) -> &'static str {
    use symphonia::core::codecs::audio::well_known as W;
    match codec {
        W::CODEC_ID_FLAC => "FLAC",
        W::CODEC_ID_MP3 => "MP3",
        W::CODEC_ID_VORBIS => "Vorbis",
        W::CODEC_ID_OPUS => "Opus",
        W::CODEC_ID_AAC => "AAC",
        W::CODEC_ID_ALAC => "ALAC",
        W::CODEC_ID_PCM_S16LE => "PCM S16LE",
        W::CODEC_ID_PCM_S16BE => "PCM S16BE",
        W::CODEC_ID_PCM_S24LE => "PCM S24LE",
        W::CODEC_ID_PCM_S32LE => "PCM S32LE",
        W::CODEC_ID_PCM_S8 => "PCM S8",
        W::CODEC_ID_PCM_F32LE => "PCM F32LE",
        W::CODEC_ID_PCM_F64LE => "PCM F64LE",
        _ => "неизвестный кодек",
    }
}

/// Отобрать стандартные теги symphonia (Название/Исполнитель/Альбом/…).
fn collect_std_tags(tags: &[symphonia::core::meta::Tag]) -> Vec<(String, String)> {
    use symphonia::core::meta::StandardTag as St;
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |label: &str, value: String| {
        let value = value.trim().to_string();
        if !value.is_empty() && !out.iter().any(|(l, _)| l == label) {
            out.push((label.to_string(), value));
        }
    };
    for tag in tags {
        if let Some(std) = &tag.std {
            match std {
                St::TrackTitle(v) => push("Название", v.to_string()),
                St::Artist(v) => push("Исполнитель", v.to_string()),
                St::AlbumArtist(v) => push("Исполнитель альбома", v.to_string()),
                St::Album(v) => push("Альбом", v.to_string()),
                St::Genre(v) => push("Жанр", v.to_string()),
                St::TrackNumber(n) => push("Номер трека", n.to_string()),
                St::DiscNumber(n) => push("Номер диска", n.to_string()),
                St::Comment(v) | St::Description(v) => push("Комментарий", v.to_string()),
                St::ReleaseDate(v) | St::RecordingDate(v) | St::OriginalReleaseDate(v) => {
                    push("Год", v.to_string())
                }
                St::ReleaseYear(v) | St::RecordingYear(v) | St::OriginalRecordingYear(v) => {
                    push("Год", v.to_string())
                }
                _ => {}
            }
        } else {
            let key_upper = tag.raw.key.to_uppercase();
            match key_upper.as_str() {
                "TITLE" => push("Название", tag.raw.value.to_string()),
                "ARTIST" => push("Исполнитель", tag.raw.value.to_string()),
                "ALBUMARTIST" | "ALBUM_ARTIST" | "ALBUM ARTIST" => {
                    push("Исполнитель альбома", tag.raw.value.to_string())
                }
                "ALBUM" => push("Альбом", tag.raw.value.to_string()),
                "DATE" | "YEAR" => push("Год", tag.raw.value.to_string()),
                "TRACKNUMBER" | "TRACK" => push("Номер трека", tag.raw.value.to_string()),
                "DISCNUMBER" | "DISC" => push("Номер диска", tag.raw.value.to_string()),
                "GENRE" => push("Жанр", tag.raw.value.to_string()),
                "COMMENT" | "DESCRIPTION" => push("Комментарий", tag.raw.value.to_string()),
                _ => {}
            }
        }
    }
    out
}

/// Декодер symphonia: формат-ридер + аудиодекодер + даунмикс/ресемплинг до
/// целевой частоты устройства.
pub struct SymphoniaDecoder {
    /// Path is a label. Rebuild the reader from this session's open file.
    path: PathBuf,
    source: std::fs::File,
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn SymphAudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    seek_target: Option<Timestamp>,
    /// Кодек-параметры дорожки (для пересоздания декодера на ResetRequired).
    codec_params: symphonia::core::codecs::audio::AudioCodecParameters,
    sample_rate: u32,
    channels: u16,
    duration_us: Option<u64>,
    /// Целевая частота устройства.
    target_rate: u32,
    /// Характеристики дорожки (панель «ⓘ») — снимаются при открытии.
    info: TrackInfo,
    /// Достигнут конец потока: isomp4-ридер symphonia 0.6 после этого не
    /// ресинхронизируется — seek выполняется через переоткрытие файла.
    eof: bool,
    // Eligibility is conservative for this decoder's lifetime. Once a packet
    // was skipped/reconfigured/resampled, a later matching spec cannot prove
    // continuous native PCM through this source.
    gapless_clean: bool,
    resampler: LinearResampler,
    /// Скратч: interleaved f32 всех каналов пакета (до даунмикса).
    inter_buf: Vec<f32>,
    /// Скратч: стерео на исходной частоте.
    stereo_buf: Vec<f32>,
    /// Обложка (лениво, один поиск по метаданным).
    cover: Option<Vec<u8>>,
    cover_searched: bool,
}

impl SymphoniaDecoder {
    /// Speculative local successor: metadata and PCM come from the same
    /// verified handle; do not re-open the pathname for cover extraction.
    pub(crate) fn open_gapless(path: &Path, target_rate: u32) -> anyhow::Result<Self> {
        anyhow::ensure!(target_rate > 0, "invalid audio output rate");
        anyhow::ensure!(
            crate::playlists::plain_local(path),
            "not a plain local audio source"
        );
        let version = crate::files::FileVersion::read(path)?;
        let file = std::fs::File::open(path)?;
        anyhow::ensure!(
            crate::files::FileVersion::from_file(&file)? == version,
            "audio source changed"
        );
        let mut decoder = Self::from_file(path, target_rate, file)?;
        anyhow::ensure!(
            crate::files::FileVersion::from_file(&decoder.source)? == version,
            "audio source changed"
        );
        version.verify(path)?;
        decoder.info.source_version = Some(version);
        // Even if later metadata extraction behavior changes, a speculative
        // source must not look up cover art through a pathname reopen.
        decoder.cover_searched = true;
        Ok(decoder)
    }

    /// Transfer only the cover already obtained by the native probe.
    pub(crate) fn take_gapless_cover(&mut self) -> Option<Vec<u8>> {
        self.cover.take()
    }

    pub fn open(path: &Path, target_rate: u32) -> Result<Self, AudioError> {
        if target_rate == 0 {
            return Err(AudioError::Symphonia("нулевая частота устройства".into()));
        }
        let version = crate::files::FileVersion::read(path).ok();
        let src = std::fs::File::open(path).map_err(SymphError::IoError)?;
        let opened_version = crate::files::FileVersion::from_file(&src).ok();
        let mut decoder = Self::from_file(path, target_rate, src)?;
        if decoder.cover.is_none() {
            decoder.cover = extract_cover_with_lofty(path);
        }
        decoder.info.source_version = version.filter(|v| {
            Some(*v) == opened_version
                && crate::files::FileVersion::from_file(&decoder.source).ok() == Some(*v)
                && v.verify(path).is_ok()
        });
        Ok(decoder)
    }

    fn from_file(path: &Path, target_rate: u32, src: std::fs::File) -> Result<Self, AudioError> {
        let source = src.try_clone().map_err(SymphError::IoError)?;
        // Размер файла — для оценки битрейта (панель «ⓘ»); диск читает
        // рабочий поток декодирования (инвариант №3), UI-поток не трогает.
        let file_size = src.metadata().map(|m| m.len()).unwrap_or(0);

        let mut hint = Hint::new();
        if let Some(ext) = path.extension() {
            hint.with_extension(&ext.to_string_lossy());
        }

        let mss = MediaSourceStream::new(Box::new(src), MediaSourceStreamOptions::default());
        let mut reader = symphonia::default::get_probe().probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;

        let probed_cover = reader.metadata().current().and_then(|rev| {
            Self::pick_visual(&rev.media.visuals)
                .or_else(|| {
                    rev.per_track
                        .iter()
                        .find_map(|t| Self::pick_visual(&t.metadata.visuals))
                })
                .map(|v| v.data.to_vec())
        });

        // Первая аудиодорожка контейнера.
        let track = reader
            .tracks()
            .iter()
            .find(|t| matches!(t.codec_params, Some(CodecParameters::Audio(_))))
            .ok_or_else(|| AudioError::UnsupportedFormat("нет аудиодорожки в контейнере".into()))?
            .clone();

        let track_id = track.id;
        let codec_params = match track.codec_params {
            Some(CodecParameters::Audio(p)) => p,
            _ => return Err(AudioError::UnsupportedFormat("не аудиодорожка".into())),
        };

        // Prefer track timing. Matroska may declare only the segment duration,
        // which need not describe the selected track in a multitrack file.
        let sample_rate = codec_params.sample_rate.unwrap_or(target_rate);
        if sample_rate == 0 {
            return Err(AudioError::Symphonia("нулевая частота дорожки".into()));
        }
        let duration_us = track
            .time_base
            .zip(track.duration)
            .and_then(|(tb, dur)| tb.calc_duration(dur))
            .and_then(|t| u64::try_from(t.as_micros()).ok())
            .or_else(|| {
                track
                    .num_frames
                    .map(|n| n.saturating_mul(1_000_000) / u64::from(sample_rate))
            })
            .or_else(|| {
                if reader.tracks().len() != 1 {
                    return None;
                }
                let media = reader.media_info();
                let duration = media.time_base?.calc_duration(media.duration?)?;
                u64::try_from(duration.as_micros()).ok()
            });

        // Теги (медиа-уровень, затем дорожка-уровень) — для панели «ⓘ».
        let mut cover = probed_cover;
        let tags = reader
            .metadata()
            .skip_to_latest()
            .map(|rev| {
                if cover.is_none() {
                    cover = Self::pick_visual(&rev.media.visuals)
                        .or_else(|| {
                            rev.per_track
                                .iter()
                                .find_map(|t| Self::pick_visual(&t.metadata.visuals))
                        })
                        .map(|v| v.data.to_vec());
                }
                let mut tags = collect_std_tags(&rev.media.tags);
                for per_track in &rev.per_track {
                    for (label, value) in collect_std_tags(&per_track.metadata.tags) {
                        if !tags.iter().any(|(l, _)| *l == label) {
                            tags.push((label, value));
                        }
                    }
                }
                tags
            })
            .unwrap_or_default();

        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())?;

        let bits_per_sample = codec_params.bits_per_sample.or_else(|| {
            use symphonia::core::codecs::audio::well_known as W;
            match codec_params.codec {
                W::CODEC_ID_PCM_S16LE | W::CODEC_ID_PCM_S16BE => Some(16),
                W::CODEC_ID_PCM_S24LE => Some(24),
                W::CODEC_ID_PCM_S32LE | W::CODEC_ID_PCM_F32LE => Some(32),
                W::CODEC_ID_PCM_S8 => Some(8),
                W::CODEC_ID_PCM_F64LE => Some(64),
                _ => None,
            }
        });

        let info = TrackInfo {
            source_version: None,
            backend: "Symphonia",
            codec: codec_name(codec_params.codec).to_string(),
            sample_rate,
            channels: codec_params
                .channels
                .as_ref()
                .map_or(0, |c| c.count() as u16),
            duration_us,
            bitrate_bps: None,
            bits_per_sample,
            file_size,
            tags,
        };

        tracing::info!(
            target: "audio",
            path = %path.display(),
            track_id,
            sample_rate,
            channels = codec_params.channels.as_ref().map(|c| c.count()).unwrap_or(0),
            duration_us = duration_us.unwrap_or(0),
            "декодер symphonia готов"
        );

        let gapless_clean = codec_params.sample_rate == Some(target_rate);
        Ok(Self {
            path: path.to_path_buf(),
            source,
            reader,
            decoder,
            track_id,
            time_base: track.time_base,
            seek_target: None,
            codec_params,
            sample_rate,
            channels: info.channels,
            duration_us,
            target_rate,
            info,
            eof: false,
            gapless_clean,
            resampler: LinearResampler::new(sample_rate, target_rate),
            inter_buf: Vec::new(),
            stereo_buf: Vec::new(),
            cover,
            cover_searched: true,
        })
    }

    /// Пересоздать кодек-декодер после ResetRequired (смена спецификации).
    fn recreate_decoder(&mut self) -> Result<(), AudioError> {
        self.decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&self.codec_params, &AudioDecoderOptions::default())?;
        Ok(())
    }

    /// Перемотка без восстановления: seek ридера + сброс декодера/ресемплера.
    fn seek_internal(&mut self, pos_us: u64) -> Result<(), AudioError> {
        use symphonia::core::{
            codecs::audio::well_known::CODEC_ID_FLAC, formats::well_known::FORMAT_ID_MKV,
        };

        // Symphonia can skip the containing SimpleBlock when Matroska
        // omits its duration. Seek one maximum FLAC block earlier (the
        // STREAMINFO block size is 16-bit) and trim to the original PTS.
        let time = Time::from_nanos_u64(pos_us.saturating_mul(1_000));
        let target = self.time_base.and_then(|tb| tb.calc_timestamp(time));
        let preroll_us = if self.reader.format_info().format == FORMAT_ID_MKV
            && self.codec_params.codec == CODEC_ID_FLAC
            && target.is_some()
        {
            (u64::from(u16::MAX) * 1_000_000).div_ceil(u64::from(self.sample_rate))
        } else {
            0
        };
        let reached = self.reader.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from_nanos_u64(pos_us.saturating_sub(preroll_us).saturating_mul(1_000)),
                track_id: Some(self.track_id),
            },
        )?;
        self.seek_target = if preroll_us > 0 {
            target
        } else {
            Some(reached.required_ts)
        };
        self.decoder.reset();
        self.resampler.reset();
        self.inter_buf.clear();
        self.stereo_buf.clear();
        Ok(())
    }

    /// Выбор лучшей обложки: FrontCover приоритетнее прочих визуалов.
    fn pick_visual(visuals: &[Visual]) -> Option<&Visual> {
        let mut fallback: Option<&Visual> = None;
        for v in visuals {
            if v.data.is_empty() {
                continue;
            }
            if v.usage == Some(StandardVisualKey::FrontCover) {
                return Some(v);
            }
            if v.media_type
                .as_deref()
                .is_some_and(|m| m.starts_with("image/"))
                && fallback.is_none()
            {
                fallback = Some(v);
            }
        }
        fallback
    }
}

/// Извлечение обложки через lofty: фоллбэк для FLAC/MP3/ID3/Vorbis.
fn extract_cover_with_lofty(path: &Path) -> Option<Vec<u8>> {
    use lofty::file::TaggedFileExt;
    use lofty::picture::PictureType;
    use lofty::probe::Probe;

    let tagged_file = Probe::open(path).ok()?.read().ok()?;
    let tags = tagged_file.tags();

    // Приоритет 1: FrontCover
    for tag in tags {
        for pic in tag.pictures() {
            if pic.pic_type() == PictureType::CoverFront && !pic.data().is_empty() {
                tracing::info!(target: "audio", bytes = pic.data().len(), "lofty: обложка CoverFront найдена");
                return Some(pic.data().to_vec());
            }
        }
    }

    // Приоритет 2: любая картинка с непустыми данными
    for tag in tags {
        for pic in tag.pictures() {
            if !pic.data().is_empty() {
                tracing::info!(target: "audio", bytes = pic.data().len(), "lofty: обложка найдена");
                return Some(pic.data().to_vec());
            }
        }
    }

    None
}

impl AudioDecoder for SymphoniaDecoder {
    fn gapless_format(&self) -> Option<(u32, u16)> {
        use symphonia::core::{
            audio::layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO},
            codecs::audio::well_known as codec,
            formats::well_known as format,
        };
        let version = self.info.source_version?;
        if !self.gapless_clean
            || !crate::playlists::plain_local(&self.path)
            || crate::files::FileVersion::from_file(&self.source).ok() != Some(version)
            || version.verify(&self.path).is_err()
            || self.sample_rate != self.target_rate
        {
            return None;
        }
        let native = match self.reader.format_info().format {
            format::FORMAT_ID_FLAC => self.codec_params.codec == codec::CODEC_ID_FLAC,
            format::FORMAT_ID_WAVE => matches!(
                self.codec_params.codec,
                codec::CODEC_ID_PCM_S16LE
                    | codec::CODEC_ID_PCM_S24LE
                    | codec::CODEC_ID_PCM_S32LE
                    | codec::CODEC_ID_PCM_F32LE
                    | codec::CODEC_ID_PCM_F64LE
            ),
            _ => false,
        };
        let channels = self.codec_params.channels.as_ref()?;
        (native
            && matches!(self.sample_rate, 8_000..=192_000)
            && ((*channels == CHANNEL_LAYOUT_MONO && self.channels == 1)
                || (*channels == CHANNEL_LAYOUT_STEREO && self.channels == 2)))
            .then_some((self.sample_rate, self.channels))
    }
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn duration_us(&self) -> Option<u64> {
        self.duration_us
    }

    fn track_info(&self) -> TrackInfo {
        self.info.clone()
    }

    fn decode_next_packet(&mut self, out_pcm: &mut Vec<f32>) -> Result<DecodeStatus, AudioError> {
        out_pcm.clear();
        if self.eof {
            return Ok(DecodeStatus::Eof);
        }
        for _ in 0..DECODE_BUDGET {
            let packet = match self.reader.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => {
                    self.eof = true;
                    self.resampler.finish(out_pcm);
                    return Ok(if out_pcm.is_empty() {
                        DecodeStatus::Eof
                    } else {
                        DecodeStatus::Progress
                    });
                }
                Err(SymphError::ResetRequired) => {
                    self.gapless_clean = false;
                    // Список дорожек мог измениться — пересоздаём декодер.
                    self.recreate_decoder()?;
                    continue;
                }
                Err(err) => {
                    self.gapless_clean = false;
                    return Err(err.into());
                }
            };

            if packet.track_id != self.track_id {
                continue; // не аудио-дорожка (обложки/тексты в контейнере)
            }

            let buf = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                // Повреждённый пакет — пропускаем, продолжаем декодирование.
                Err(SymphError::DecodeError(_)) => {
                    self.gapless_clean = false;
                    continue;
                }
                Err(SymphError::ResetRequired) => {
                    self.gapless_clean = false;
                    self.recreate_decoder()?;
                    continue;
                }
                Err(err) => {
                    self.gapless_clean = false;
                    return Err(err.into());
                }
            };

            // Спецификация потока могла смениться (mid-stream) — синхронизируем
            // ресемплер и кэшированные параметры.
            let spec: &AudioSpec = buf.spec();
            let rate = spec.rate();
            let channels = spec.channels().count();
            if self.codec_params.sample_rate != Some(rate)
                || rate != self.target_rate
                || self.codec_params.channels.as_ref() != Some(spec.channels())
            {
                self.gapless_clean = false;
            }
            if rate == 0 || channels == 0 {
                return Err(AudioError::Symphonia("недопустимый формат PCM".into()));
            }
            if rate != self.sample_rate || channels != self.channels as usize {
                self.resampler.finish(out_pcm);
                self.sample_rate = rate;
                self.channels = u16::try_from(channels).unwrap_or(2);
                self.resampler = LinearResampler::new(rate, self.target_rate);
            }

            // Конвейер пакета: любой формат сэмплов -> f32 interleaved ->
            // даунмикс до стерео -> ресемплинг до частоты устройства.
            self.inter_buf.clear();
            buf.copy_to_vec_interleaved::<f32>(&mut self.inter_buf);
            downmix_to_stereo(&self.inter_buf, spec.channels(), &mut self.stereo_buf);
            // Accurate seeks land on a packet boundary at or before the target.
            // Decode for codec history, but exclude preroll from the resampler.
            let mut skip = 0;
            if let Some(target) = self.seek_target {
                if let Some(tb) = self.time_base
                    && target > packet.pts
                {
                    let ticks = target.get().abs_diff(packet.pts.get());
                    let frames =
                        (u128::from(ticks) * u128::from(tb.numer.get()) * u128::from(rate))
                            .div_ceil(u128::from(tb.denom.get()));
                    if frames >= (self.stereo_buf.len() / 2) as u128 {
                        continue;
                    }
                    skip = frames as usize * 2;
                }
                self.seek_target = None;
            }
            self.resampler.push(&self.stereo_buf[skip..], out_pcm);
            self.eof = false;
            if out_pcm.is_empty() {
                continue; // пустой/полностью тримированный пакет
            }
            return Ok(DecodeStatus::Progress);
        }
        Ok(DecodeStatus::Progress)
    }

    fn seek(&mut self, pos_us: u64) -> Result<(), AudioError> {
        // После EOF isomp4-ридер symphonia 0.6 не ресинхронизируется —
        // переоткрываем файл и перематываем с чистого состояния.
        if !self.eof {
            if let Ok(()) = self.seek_internal(pos_us) {
                return Ok(());
            }
            tracing::warn!(
                target: "audio",
                path = %self.path.display(),
                "seek не удался — переоткрываю файл"
            );
        }
        // The handles share an offset. Only rewind after abandoning the old
        // reader, on this decoder's worker. A tag save or external replacement
        // can change what reopening the pathname would play.
        use std::io::Seek;
        self.eof = true;
        self.source.rewind().map_err(SymphError::IoError)?;
        let file = self.source.try_clone().map_err(SymphError::IoError)?;
        let mut fresh = Self::from_file(&self.path, self.target_rate, file)?;
        fresh.seek_internal(pos_us)?;
        fresh.info.source_version = self.info.source_version;
        fresh.gapless_clean &= self.gapless_clean;
        fresh.cover = self.cover.take();
        fresh.cover_searched = self.cover_searched;
        *self = fresh;
        Ok(())
    }

    fn extract_cover_art(&mut self) -> Option<Vec<u8>> {
        if let Some(cover) = &self.cover {
            return Some(cover.clone());
        }
        if !self.cover_searched {
            self.cover_searched = true;
            let mut metadata = self.reader.metadata();
            let revision = if let Some(rev) = metadata.current() {
                Some(rev)
            } else {
                metadata.skip_to_latest()
            };
            if let Some(rev) = revision {
                let picked = Self::pick_visual(&rev.media.visuals).or_else(|| {
                    rev.per_track
                        .iter()
                        .find_map(|t| Self::pick_visual(&t.metadata.visuals))
                });
                self.cover = picked.map(|v| v.data.to_vec());
            }
            if self.cover.is_none() {
                self.cover = extract_cover_with_lofty(&self.path);
            }
        }
        self.cover.clone()
    }
}

/// Декодер FFmpeg (фолбэк): libavformat (демультиплексирование) +
/// libavcodec + libswresample -> interleaved stereo f32 на частоте устройства.
/// Инициализирует FFmpeg через [`super::ffmpeg_lazy::FfmpegRuntime::get`].
pub struct FfmpegAudioDecoder {
    path: PathBuf,
    fmt: super::ffmpeg_lazy::ffi::AvFormat,
    stream_index: usize,
    /// Time base аудиопотока (для пересчёта seek).
    time_base: av::AVRational,
    start_ts: i64,
    seek_target: Option<i64>,
    skip_frames: usize,
    caf_alac: bool,
    codec: super::ffmpeg_lazy::ffi::AvCodecCtx,
    swr: super::ffmpeg_lazy::ffi::Swr,
    pkt: super::ffmpeg_lazy::ffi::AvPacket,
    frame: super::ffmpeg_lazy::ffi::AvFrame,
    sample_rate: u32,
    channels: u16,
    duration_us: Option<u64>,
    target_rate: u32,
    /// Характеристики дорожки (панель «ⓘ») — снимаются при открытии.
    info: TrackInfo,
    /// Конец демультиплексированного потока (далее — сброс декодера).
    src_eof: bool,
    /// Декодер сброшен (null-пакет отправлен) — после этого только Eof.
    eof_flushed: bool,
    /// Скратч: выход swr (interleaved stereo f32) текущего кадра.
    scratch: Vec<f32>,
}

impl FfmpegAudioDecoder {
    pub fn open(path: &Path, target_rate: u32) -> Result<Self, AudioError> {
        Self::open_inner(path, Some(target_rate))
    }

    // Only the offline reader omits a playback target. Never mix, clamp or
    // change the source sample rate when reading samples for edits.
    fn open_inner(path: &Path, playback_rate: Option<u32>) -> Result<Self, AudioError> {
        // Инвариант №2: инициализация строго здесь (фолбэк symphonia).
        super::ffmpeg_lazy::FfmpegRuntime::get().map_err(|e| AudioError::Ffmpeg(e.to_string()))?;
        let version = crate::files::FileVersion::read(path).ok();
        let fmt = super::ffmpeg_lazy::ffi::AvFormat::open(path)?;
        let stream_index = fmt.best_stream(av::AVMediaType::AVMEDIA_TYPE_AUDIO)?;
        let stream = unsafe { fmt.stream(stream_index) };
        let codec = super::ffmpeg_lazy::ffi::AvCodecCtx::open_decoder(stream)?;
        // SAFETY: the live format owns the selected demuxer's static name.
        let caf_alac = unsafe {
            (*codec.as_ptr()).codec_id == av::AVCodecID::AV_CODEC_ID_ALAC
                && std::ffi::CStr::from_ptr((*(*fmt.as_ptr()).iformat).name) == c"caf"
        };

        let (time_base, codecpar_duration) = unsafe {
            let tb = (*stream).time_base;
            let dur = (*stream).duration;
            (tb, dur)
        };
        // SAFETY: stream is owned by fmt.
        let start_ts = match unsafe { (*stream).start_time } {
            super::ffmpeg_lazy::AV_NOPTS_VALUE => 0,
            ts => ts,
        };
        let sample_rate = unsafe { (*codec.as_ptr()).sample_rate };
        let channels = unsafe { (*codec.as_ptr()).ch_layout.nb_channels };
        let sample_fmt = unsafe { (*codec.as_ptr()).sample_fmt };
        let in_rate = unsafe { (*codec.as_ptr()).sample_rate };
        let duration_us = fmt.duration_us().or_else(|| {
            // Потоковая длительность: кадры * time_base -> мкс.
            (codecpar_duration > 0)
                .then(|| unsafe {
                    av::av_rescale_q(
                        codecpar_duration,
                        time_base,
                        av::AVRational {
                            num: 1,
                            den: 1_000_000,
                        },
                    )
                })
                .and_then(|us| u64::try_from(us).ok())
        });

        // SAFETY: codec owns this layout until the next decode call.
        let layout = unsafe { &(*codec.as_ptr()).ch_layout };
        let (swr, target_rate) = if let Some(rate) = playback_rate {
            (
                super::ffmpeg_lazy::ffi::Swr::to_stereo_f32(
                    layout,
                    sample_fmt,
                    in_rate,
                    rate as i32,
                )?,
                rate,
            )
        } else {
            if !(1..=8).contains(&channels) || !(1..=384_000).contains(&in_rate) {
                return Err(AudioError::Ffmpeg("Неподдерживаемый формат PCM".into()));
            }
            (
                super::ffmpeg_lazy::ffi::Swr::to_f32(layout, sample_fmt, in_rate, layout, in_rate)?,
                in_rate as u32,
            )
        };

        // Теги контейнера + имя кодека + битрейт декодера (панель «ⓘ»).
        // SAFETY: чтение полей валидного контекста/контейнера.
        let (codec_name, bit_rate, bits_per_sample) = unsafe {
            let c = &*codec.as_ptr();
            let name = av::avcodec_get_name(c.codec_id);
            // Decoder output precision (often float32) says nothing about the
            // original bit depth of e.g. AAC or Opus.
            let bits = if c.bits_per_raw_sample > 0 {
                c.bits_per_raw_sample
            } else {
                av::av_get_exact_bits_per_sample(c.codec_id)
            };
            (
                if !name.is_null() {
                    std::ffi::CStr::from_ptr(name)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    "неизвестный кодек".into()
                },
                (c.bit_rate > 0).then(|| u64::try_from(c.bit_rate).unwrap_or(0)),
                (bits > 0).then_some(bits as u32),
            )
        };
        let meta = unsafe { (*fmt.as_ptr()).metadata };
        let dict = |key: &[u8]| -> String {
            unsafe {
                let entry = av::av_dict_get(meta, key.as_ptr().cast(), core::ptr::null(), 0);
                if !entry.is_null() {
                    std::ffi::CStr::from_ptr((*entry).value)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    Default::default()
                }
            }
        };
        let mut tags = Vec::new();
        for (key, label) in [
            (b"title\0".as_slice(), "Название"),
            (b"artist\0", "Исполнитель"),
            (b"album_artist\0", "Исполнитель альбома"),
            (b"albumartist\0", "Исполнитель альбома"),
            (b"album\0", "Альбом"),
            (b"date\0", "Год"),
            (b"year\0", "Год"),
            (b"track\0", "Номер трека"),
            (b"disc\0", "Номер диска"),
            (b"genre\0", "Жанр"),
            (b"comment\0", "Комментарий"),
            (b"description\0", "Комментарий"),
        ] {
            let value = dict(key);
            if !value.is_empty() && !tags.iter().any(|(l, _)| l == label) {
                tags.push((label.to_string(), value));
            }
        }
        let info = TrackInfo {
            source_version: version.filter(|v| v.verify(path).is_ok()),
            backend: "FFmpeg",
            codec: codec_name,
            sample_rate: u32::try_from(sample_rate).unwrap_or(target_rate),
            channels: u16::try_from(channels).unwrap_or(2),
            duration_us,
            bitrate_bps: bit_rate,
            bits_per_sample,
            file_size: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            tags,
        };

        tracing::info!(
            target: "audio",
            path = %path.display(),
            stream_index,
            sample_rate,
            channels,
            duration_us = duration_us.unwrap_or(0),
            "декодер ffmpeg готов (фолбэк symphonia)"
        );

        Ok(Self {
            path: path.to_path_buf(),
            fmt,
            stream_index,
            time_base,
            start_ts,
            seek_target: None,
            skip_frames: 0,
            caf_alac,
            codec,
            swr,
            pkt: super::ffmpeg_lazy::ffi::AvPacket::new(),
            frame: super::ffmpeg_lazy::ffi::AvFrame::new(),
            sample_rate: u32::try_from(sample_rate).unwrap_or(target_rate),
            channels: u16::try_from(channels).unwrap_or(2),
            duration_us,
            target_rate,
            info,
            src_eof: false,
            eof_flushed: false,
            scratch: Vec::new(),
        })
    }

    /// Конверсия декодированного `AVFrame` в stereo f32 на целевой частоте
    /// (swr; выход дописывается в `out`).
    fn convert_frame(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError> {
        // SAFETY: frame валиден (заполнен avcodec_receive_frame).
        let frame = unsafe { &*self.frame.as_ptr() };
        let n = frame.nb_samples;
        if n <= 0 {
            return Ok(());
        }
        self.swr.validate_input(frame)?;
        let pts = if frame.best_effort_timestamp != super::ffmpeg_lazy::AV_NOPTS_VALUE {
            frame.best_effort_timestamp
        } else {
            frame.pts
        };
        if let Some(target) = self.seek_target.take()
            && pts != super::ffmpeg_lazy::AV_NOPTS_VALUE
        {
            // SAFETY: time-base conversion only. Count output-rate samples
            // across frames, including samples delayed in swresample.
            self.skip_frames = unsafe {
                av::av_rescale_q(
                    target.saturating_sub(pts).max(0),
                    self.time_base,
                    av::AVRational {
                        num: 1,
                        den: self.target_rate as i32,
                    },
                )
            }
            .max(0) as usize;
        }
        // Ёмкость с запасом на ресемплинг (target/src может быть > 1).
        let cap = (f64::from(n) * f64::from(self.target_rate) / f64::from(self.sample_rate.max(1)))
            .ceil() as usize
            + 64;
        self.scratch.clear();
        self.scratch.resize(cap * 2, 0.0);
        let out_ptr = self.scratch.as_mut_ptr() as *mut u8;
        let mut out_ptrs = [out_ptr];
        // SAFETY: extended_data указывает на планы входного кадра (nb_samples
        // валидных сэмплов); выходной буфер — cap*2 f32.
        let converted = unsafe {
            av::swr_convert(
                self.swr.as_mut_ptr(),
                out_ptrs.as_mut_ptr(),
                cap as i32,
                frame.extended_data as *mut *const u8,
                n,
            )
        };
        self.append_converted(converted, out)
    }

    fn append_converted(&mut self, converted: i32, out: &mut Vec<f32>) -> Result<(), AudioError> {
        if converted < 0 {
            return Err(super::ffmpeg_lazy::AvError::new(converted, "swr_convert").into());
        }
        let skip = self.skip_frames.min(converted as usize);
        self.skip_frames -= skip;
        out.extend(
            self.scratch[skip * 2..converted as usize * 2]
                .iter()
                .copied()
                .map(pcm_sample),
        );
        Ok(())
    }
}

// The CAF demuxer subtracts the packet table remainder from the final
// duration (in samples) and also passes it to the decoder as discard padding.
// Some encoders already write a short ALAC block. Preserve real padding,
// priming and all unrelated side data.
fn correct_caf_alac_tail(packet: &mut super::ffmpeg_lazy::ffi::AvPacket) {
    // SAFETY: the packet returned by av_read_frame owns its side data.
    // Inspect only the first seven payload bytes and the 10-byte skip record.
    unsafe {
        let pkt = packet.as_mut_ptr();
        if (*pkt).size < 7 || (*pkt).duration <= 0 || (*pkt).data.is_null() {
            return;
        }
        let mut size = 0;
        let side = av::av_packet_get_side_data(
            pkt,
            av::AVPacketSideDataType::AV_PKT_DATA_SKIP_SAMPLES,
            &mut size,
        );
        if side.is_null() || size < 10 {
            return;
        }
        let header = &*(*pkt).data.cast::<[u8; 7]>();
        let skip = &mut *side.cast::<[u8; 10]>();
        if skip[..4] == [0; 4] && skip[9] == 0 && alac_short_block(header, (*pkt).duration) {
            skip[4..8].fill(0);
        }
    }
}

fn alac_short_block(header: &[u8; 7], duration: i64) -> bool {
    // ALAC element header (libavcodec/alac.c, decode_element): explicit
    // length flag at bit 19, then a 32-bit sample count starting at bit 23.
    let [_, _, a, b, c, d, e] = *header;
    let count = (u32::from_be_bytes([a, b, c, d]) << 7) | u32::from(e >> 1);
    a & 0x10 != 0 && i64::from(count) == duration
}

// Offline editing must retain mono and multichannel samples before any
// playback downmix. Reuse the same input, skip sample and drain logic.
pub(crate) struct FfmpegPcmSource(FfmpegAudioDecoder);

impl FfmpegPcmSource {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let decoder = FfmpegAudioDecoder::open_inner(path, None)?;
        // Symphonia selected the first audio track, while libavformat uses
        // best_stream. Reject ambiguous selections instead of editing another track.
        let streams = (0..decoder.fmt.nb_streams())
            .filter(|&i| {
                // SAFETY: index bounded by this live AVFormatContext.
                unsafe {
                    (*(*decoder.fmt.stream(i)).codecpar).codec_type
                        == av::AVMediaType::AVMEDIA_TYPE_AUDIO
                }
            })
            .count();
        anyhow::ensure!(
            streams == 1
                && (decoder.info.codec != "aac"
                    || ((1..=6).contains(&decoder.channels)
                        && (8_000..=48_000).contains(&decoder.sample_rate))),
            "Для редактирования нужна одна поддерживаемая аудиодорожка"
        );
        Ok(Self(decoder))
    }

    pub fn format(&self) -> (u32, u16) {
        (self.0.sample_rate, self.0.channels)
    }

    pub fn read(&mut self, pcm: &mut Vec<f32>) -> Result<bool, AudioError> {
        Ok(self.0.decode_pcm::<true>(pcm)? == DecodeStatus::Progress)
    }
}

impl FfmpegAudioDecoder {
    fn decode_pcm<const SOURCE_LAYOUT: bool>(
        &mut self,
        out_pcm: &mut Vec<f32>,
    ) -> Result<DecodeStatus, AudioError> {
        out_pcm.clear();
        for _ in 0..DECODE_BUDGET {
            match super::ffmpeg_lazy::ffi::receive_frame(
                self.codec.as_mut_ptr(),
                self.frame.as_mut_ptr(),
            ) {
                super::ffmpeg_lazy::ffi::Receive::Frame => {
                    if SOURCE_LAYOUT {
                        // SAFETY: receive_frame returned a live ref-counted AVFrame.
                        let f = unsafe { &*self.frame.as_ptr() };
                        self.swr.validate_input(f)?;
                        let channels = usize::from(self.channels);
                        // SAFETY: the decoder supplied this format and validate_input
                        // matched it against the configured conversion.
                        let fmt = unsafe { (*self.codec.as_ptr()).sample_fmt };
                        // SAFETY: only query the format descriptor.
                        let (planar, width) = unsafe {
                            (
                                av::av_sample_fmt_is_planar(fmt) != 0,
                                av::av_get_bytes_per_sample(fmt),
                            )
                        };
                        let planes = if planar { channels } else { 1 };
                        let samples = (f.nb_samples as usize).saturating_mul(channels);
                        if f.format != fmt as i32
                            || f.nb_samples <= 0
                            || samples > 4 * 1024 * 1024
                            || width <= 0
                            || i64::from(f.linesize[0])
                                < (samples / planes) as i64 * i64::from(width)
                            || f.data[..planes].iter().any(|p| p.is_null())
                        {
                            return Err(AudioError::Ffmpeg("Неверный буфер PCM".into()));
                        }
                        out_pcm.resize(samples, 0.0);
                        // Older libswresample takes mutable plane tables. Keep
                        // those tables local and the decoder's samples read-only.
                        let mut input = f.data.map(|plane| plane.cast_const());
                        let mut output = [out_pcm.as_mut_ptr().cast::<u8>()];
                        // SAFETY: checked, live decoder planes. The single packed
                        // float output plane holds all channels of the frame.
                        let converted = unsafe {
                            av::swr_convert(
                                self.swr.as_mut_ptr(),
                                output.as_mut_ptr(),
                                f.nb_samples,
                                input.as_mut_ptr(),
                                f.nb_samples,
                            )
                        };
                        // Layout and rate are unchanged. Only sample format
                        // conversion is expected, with no delay to flush.
                        if converted != f.nb_samples {
                            return Err(AudioError::Ffmpeg("Неполное преобразование PCM".into()));
                        }
                        return Ok(DecodeStatus::Progress);
                    }
                    self.convert_frame(out_pcm)?;
                    if !out_pcm.is_empty() {
                        return Ok(DecodeStatus::Progress);
                    }
                    // Пустой кадр (тримирование/дроп) — продолжаем.
                }
                super::ffmpeg_lazy::ffi::Receive::NeedInput => {
                    if self.src_eof {
                        if self.eof_flushed {
                            return Ok(DecodeStatus::Eof);
                        }
                        self.eof_flushed = true;
                        // SAFETY: null-пакет = сигнал сброса декодера.
                        let code = unsafe {
                            av::avcodec_send_packet(self.codec.as_mut_ptr(), core::ptr::null())
                        };
                        if code < 0 && code != super::ffmpeg_lazy::AVERROR_EOF {
                            return Err(self
                                .codec
                                .decoder_error(code, "avcodec_send_packet(flush)")
                                .into());
                        }
                        continue;
                    }
                    // SAFETY: оба указателя валидны.
                    let code =
                        unsafe { av::av_read_frame(self.fmt.as_mut_ptr(), self.pkt.as_mut_ptr()) };
                    if code < 0 {
                        if code == super::ffmpeg_lazy::AVERROR_EOF {
                            self.src_eof = true;
                            continue;
                        }
                        return Err(super::ffmpeg_lazy::AvError::new(code, "av_read_frame").into());
                    }
                    // SAFETY: чтение индекса валидного пакета.
                    let pkt_stream = unsafe { (*self.pkt.as_mut_ptr()).stream_index };
                    if pkt_stream as usize != self.stream_index {
                        // Не аудио-дорожка (обложки/тексты) — пропускаем.
                        unsafe { av::av_packet_unref(self.pkt.as_mut_ptr()) };
                        continue;
                    }
                    if self.caf_alac {
                        correct_caf_alac_tail(&mut self.pkt);
                    }
                    // SAFETY: пакет и контекст валидны.
                    let code = unsafe {
                        av::avcodec_send_packet(self.codec.as_mut_ptr(), self.pkt.as_mut_ptr())
                    };
                    unsafe { av::av_packet_unref(self.pkt.as_mut_ptr()) };
                    if code < 0 {
                        // receive_frame already requested input. A second EAGAIN
                        // here violates the codec contract and loses this packet.
                        return Err(self.codec.decoder_error(code, "avcodec_send_packet").into());
                    }
                }
                super::ffmpeg_lazy::ffi::Receive::Eof => {
                    if SOURCE_LAYOUT {
                        return Ok(DecodeStatus::Eof);
                    }
                    // Drain swr only after all delayed codec frames have passed through it.
                    // Вытолкнуть остаток ресемплера swr (внутренняя задержка).
                    self.scratch.clear();
                    self.scratch.resize(4096 * 2, 0.0);
                    let mut out_ptrs = [self.scratch.as_mut_ptr().cast::<u8>()];
                    // SAFETY: null-вход = дренаж внутреннего буфера swr.
                    let drained = unsafe {
                        av::swr_convert(
                            self.swr.as_mut_ptr(),
                            out_ptrs.as_mut_ptr(),
                            4096,
                            core::ptr::null_mut(),
                            0,
                        )
                    };
                    self.append_converted(drained, out_pcm)?;
                    if !out_pcm.is_empty() {
                        return Ok(DecodeStatus::Progress);
                    }
                    return Ok(DecodeStatus::Eof);
                }
                super::ffmpeg_lazy::ffi::Receive::Err(code) => {
                    return Err(self
                        .codec
                        .decoder_error(code, "avcodec_receive_frame")
                        .into());
                }
            }
        }
        Ok(DecodeStatus::Progress)
    }
}

impl AudioDecoder for FfmpegAudioDecoder {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn duration_us(&self) -> Option<u64> {
        self.duration_us
    }

    fn track_info(&self) -> TrackInfo {
        self.info.clone()
    }

    fn decode_next_packet(&mut self, out_pcm: &mut Vec<f32>) -> Result<DecodeStatus, AudioError> {
        self.decode_pcm::<false>(out_pcm)
    }

    fn seek(&mut self, pos_us: u64) -> Result<(), AudioError> {
        // SAFETY: чистая арифметическая функция libavutil.
        let ts = unsafe {
            av::av_rescale_q(
                i64::try_from(pos_us).unwrap_or(i64::MAX),
                av::AVRational {
                    num: 1,
                    den: 1_000_000,
                },
                self.time_base,
            )
        }
        .saturating_add(self.start_ts);
        // SAFETY: контекст валиден; seek по индексу потока в его time_base.
        let code = unsafe {
            av::av_seek_frame(
                self.fmt.as_mut_ptr(),
                self.stream_index as i32,
                ts,
                av::AVSEEK_FLAG_BACKWARD,
            )
        };
        if code < 0 {
            // Фолбэк: seek по времени контейнера (AV_TIME_BASE, мкс).
            // SAFETY: контекст валиден; -1 = seek в AV_TIME_BASE-единицах.
            let code2 = unsafe {
                av::av_seek_frame(
                    self.fmt.as_mut_ptr(),
                    -1,
                    av::av_rescale_q(
                        ts,
                        self.time_base,
                        av::AVRational {
                            num: 1,
                            den: 1_000_000,
                        },
                    ),
                    av::AVSEEK_FLAG_BACKWARD,
                )
            };
            if code2 < 0 {
                return Err(super::ffmpeg_lazy::AvError::new(code2, "av_seek_frame").into());
            }
        }
        // SAFETY: exclusive decoder ownership. Reset resampler delay and
        // history as well, so no previous audio survives the seek.
        let code = unsafe {
            av::avcodec_flush_buffers(self.codec.as_mut_ptr());
            av::swr_close(self.swr.as_mut_ptr());
            av::swr_init(self.swr.as_mut_ptr())
        };
        if code < 0 {
            return Err(super::ffmpeg_lazy::AvError::new(code, "swr_init").into());
        }
        self.seek_target = Some(ts);
        self.skip_frames = 0;
        self.src_eof = false;
        self.eof_flushed = false;
        Ok(())
    }

    fn extract_cover_art(&mut self) -> Option<Vec<u8>> {
        // Встроенная обложка (attached pic): контейнер кладёт готовый пакет
        // с изображением в `stream.attached_pic`.
        // SAFETY: перебор валидных потоков открытого контекста.
        unsafe {
            let nb = (*self.fmt.as_ptr()).nb_streams;
            for i in 0..nb as usize {
                let st = self.fmt.stream(i);
                if (*st).disposition & av::AV_DISPOSITION_ATTACHED_PIC != 0 {
                    let pic = &(*st).attached_pic;
                    if !pic.data.is_null() && pic.size > 0 {
                        let bytes =
                            std::slice::from_raw_parts(pic.data, pic.size as usize).to_vec();
                        tracing::info!(target: "audio", bytes = bytes.len(), "ffmpeg: обложка (attached pic)");
                        return Some(bytes);
                    }
                }
            }
        }
        extract_cover_with_lofty(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use symphonia::core::audio::layouts::{
        CHANNEL_LAYOUT_5P1, CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO,
    };

    #[test]
    fn music_input_errors_do_not_fall_through_to_ffmpeg() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.flac");
        assert!(matches!(
            open_decoder(&fixture, 0),
            Err(AudioError::Symphonia(_))
        ));
        assert!(matches!(
            open_decoder(&fixture.join("missing.wav"), 48_000),
            Err(AudioError::Symphonia(_))
        ));
        assert!(matches!(
            AudioError::from(SymphError::Unsupported("codec")),
            AudioError::UnsupportedFormat(_)
        ));
    }

    #[test]
    fn resampler_drains_last_interval_once_and_reset_discards_it() {
        let mut rs = LinearResampler::new(24_000, 48_000);
        let mut out = Vec::new();
        rs.push(&[0.5, -0.5], &mut out);
        rs.finish(&mut out);
        rs.finish(&mut out);
        assert_eq!(out, [0.5, -0.5, 0.5, -0.5]);
        out.clear();
        rs.push(&[1.0, 1.0], &mut out);
        rs.reset();
        rs.finish(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn resampler_passthrough_same_rate() {
        let mut rs = LinearResampler::new(48_000, 48_000);
        let mut out = Vec::new();
        let stereo = [0.1, 0.2, 0.3, 0.4];
        rs.push(&stereo, &mut out);
        assert_eq!(out, stereo);
    }

    /// Минимальный WAV-файл (PCM s16le stereo) в памяти для теста декодера.
    fn write_wav(path: &Path, rate: u32, seconds: f64) {
        use std::io::Write;
        let frames = (rate as f64 * seconds) as u32;
        let data_len = frames as usize * 4; // stereo i16
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_len as u32).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&2u16.to_le_bytes()).unwrap(); // stereo
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * 4).to_le_bytes()).unwrap(); // byte rate
        f.write_all(&4u16.to_le_bytes()).unwrap(); // block align
        f.write_all(&16u16.to_le_bytes()).unwrap(); // bits
        f.write_all(b"data").unwrap();
        f.write_all(&(data_len as u32).to_le_bytes()).unwrap();
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            let s = ((t * 440.0 * 2.0 * std::f64::consts::PI).sin() * 8000.0) as i16;
            f.write_all(&s.to_le_bytes()).unwrap();
            f.write_all(&s.to_le_bytes()).unwrap();
        }
    }

    /// Полный прогон декодера WAV: длительность, декодирование до EOF,
    /// количество кадров и seek с последующим продолжением декодирования.
    #[test]
    fn eof_replay_keeps_the_open_track_after_path_replacement() {
        let dir = crate::files::test_dir();
        let path = dir.join("song.wav");
        write_wav(&path, 48_000, 1.0);
        let mut decoder = SymphoniaDecoder::open(&path, 48_000).unwrap();
        let mut pcm = Vec::new();
        while let DecodeStatus::Progress = decoder.decode_next_packet(&mut pcm).unwrap() {}
        std::fs::rename(&path, dir.join("old.wav")).unwrap();
        write_wav(&path, 44_100, 0.1);
        decoder.seek(500_000).unwrap();
        assert_eq!(decoder.sample_rate(), 48_000);
        assert_eq!(decoder.duration_us(), Some(1_000_000));
        decoder.decode_next_packet(&mut pcm).unwrap();
        assert!(!pcm.is_empty());
        drop(decoder);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wav_decode_and_seek() {
        let dir = std::env::temp_dir().join("koma-test-wav");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sine.wav");
        write_wav(&path, 48_000, 3.0);

        let mut dec = SymphoniaDecoder::open(&path, 48_000).unwrap();
        assert_eq!(dec.sample_rate(), 48_000);
        assert_eq!(dec.channels(), 2);
        let dur = dec.duration_us().expect("WAV даёт длительность");
        // ~3 секунды, допуск на выравнивание.
        assert!((2.9..=3.1).contains(&(dur as f64 / 1.0e6)), "dur={dur}");

        // Полное декодирование до EOF.
        let mut pcm = Vec::new();
        let mut total_frames = 0u64;
        while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
            assert_eq!(pcm.len() % 2, 0, "interleaved stereo");
            total_frames += (pcm.len() / 2) as u64;
        }
        assert!(
            (140_000..=146_000).contains(&total_frames),
            "кадров: {total_frames}"
        );

        // Seek в середину и продолжение декодирования.
        dec.seek(1_500_000).unwrap();
        let mut frames_after = 0u64;
        while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
            frames_after += (pcm.len() / 2) as u64;
        }
        assert_eq!(frames_after, 72_000, "packet preroll was replayed");

        let mut resampled = open_decoder(&path, 44_100).unwrap();
        for seek in [None, Some(1_500_000), Some(0)] {
            if let Some(pos) = seek {
                resampled.seek(pos).unwrap();
            }
            let mut frames = 0;
            while resampled.decode_next_packet(&mut pcm).unwrap() == DecodeStatus::Progress {
                frames += pcm.len() / 2;
            }
            assert_eq!(
                frames,
                if seek == Some(1_500_000) {
                    66_150
                } else {
                    132_300
                }
            );
            assert_eq!(
                resampled.decode_next_packet(&mut pcm).unwrap(),
                DecodeStatus::Eof
            );
            assert!(pcm.is_empty());
        }

        // Обложки нет — None.
        assert_eq!(dec.extract_cover_art(), None);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn gapless_native_eligibility_stays_disabled_after_resampling_or_decoder_reopen() {
        let dir = crate::files::test_dir();
        let path = dir.join("song.wav");
        write_wav(&path, 48_000, 0.1);
        let mut resampled = SymphoniaDecoder::open(&path, 44_100).unwrap();
        let mut pcm = Vec::new();
        assert_eq!(resampled.gapless_format(), None);
        while resampled.decode_next_packet(&mut pcm).unwrap() == DecodeStatus::Progress {}
        resampled.seek(0).unwrap();
        assert_eq!(resampled.gapless_format(), None);
        drop(resampled);

        let mut native = SymphoniaDecoder::open_gapless(&path, 48_000).unwrap();
        while native.decode_next_packet(&mut pcm).unwrap() == DecodeStatus::Progress {}
        assert_eq!(native.gapless_format(), Some((48_000, 2)));
        // The lifetime latch is deliberately preserved through a fresh
        // reader after EOF, even if subsequent packets would match.
        native.gapless_clean = false;
        native.seek(0).unwrap();
        assert_eq!(native.gapless_format(), None);
        drop(native);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    /// Реальные файлы FLAC/MP3/OGG/AAC: генерируются ffmpeg во внешний каталог
    /// (KOMA_TEST_AUDIO_DIR) и прогоняются через полный путь декодера —
    /// открытие, длительность, seek, декодирование до EOF. Запуск:
    /// KOMA_TEST_AUDIO_DIR=/tmp/koma-audio cargo test real_formats -- --ignored
    #[test]
    #[ignore = "требует KOMA_TEST_AUDIO_DIR с файлами flac/mp3/ogg/m4a"]
    fn real_formats_decode_and_seek() {
        let dir = std::env::var("KOMA_TEST_AUDIO_DIR").expect("задайте KOMA_TEST_AUDIO_DIR");
        let dir = PathBuf::from(dir);
        let mut checked = 0usize;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "flac" | "mp3" | "ogg" | "m4a" | "aac") {
                continue;
            }
            checked += 1;
            #[cfg(all(windows, feature = "windows-system-codecs"))]
            if matches!(ext.as_str(), "m4a" | "aac") {
                assert!(matches!(
                    SymphoniaDecoder::open(&path, 48_000),
                    Err(AudioError::UnsupportedFormat(_))
                ));
            }
            let mut dec = open_decoder(&path, 48_000).unwrap_or_else(|e| panic!("{path:?}: {e}"));
            let dur = dec.duration_us();

            let mut pcm = Vec::new();
            let mut progress = 0usize;
            while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
                progress += 1;
            }
            assert!(progress > 10, "{path:?}: слишком мало пакетов ({progress})");

            // Seek в середину: декодирование должно продолжиться.
            if let Some(d) = dur {
                dec.seek(d / 2)
                    .unwrap_or_else(|e| panic!("{path:?}: seek: {e}"));
                let mut after = 0usize;
                while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
                    after += 1;
                }
                assert!(after > 0, "{path:?}: после seek нет пакетов");
            }
            // Обложка (если есть) — путь метаданных не должен паниковать.
            let cover = dec.extract_cover_art();
            tracing::info!(
                target: "test",
                path = %path.display(),
                packets = progress,
                cover_bytes = cover.as_ref().map_or(0, |c| c.len()),
                "формат декодирован"
            );
        }
        assert!(
            checked >= 4,
            "ожидались файлы FLAC/MP3/OGG/AAC, найдено: {checked}"
        );
    }

    #[test]
    fn alac_explicit_tail_must_match_caf_duration() {
        let short = [0x20, 0, 0x10, 0, 0, 0x10, 0];
        assert!(alac_short_block(&short, 2048));
        assert!(!alac_short_block(&short, 1024));
        let mut implicit = short;
        implicit[2] = 0;
        assert!(!alac_short_block(&implicit, 2048));
    }

    /// Fixture names below use the indicated codecs, 640 ms at 48 kHz, stereo,
    /// 375 Hz on the left and 750 Hz on the right, peak amplitude 1/16.
    #[test]
    #[ignore = "requires KOMA_TEST_AUDIO_VARIANTS with the stereo tone fixtures"]
    fn additional_audio_variants_decode_and_seek() {
        let dir = PathBuf::from(std::env::var_os("KOMA_TEST_AUDIO_VARIANTS").unwrap());
        for name in [
            "alac.m4b",
            "aac.m4b",
            "le.aifc",
            "ima.aifc",
            "alac.caf",
            "pcm24.aif",
            "flac.mka",
            "opus.weba",
            "wave.wave",
        ] {
            let mut dec =
                open_decoder(&dir.join(name), 48_000).unwrap_or_else(|e| panic!("{name}: {e}"));
            let info = dec.track_info();
            assert_eq!((info.sample_rate, info.channels), (48_000, 2), "{name}");
            assert!(
                matches!(info.duration_us, Some(630_000..=660_000)),
                "{name}: {info:?}"
            );
            if name == "pcm24.aif" {
                assert_eq!(info.bits_per_sample, Some(24));
            }
            for start in [0, 320_000] {
                if start > 0 {
                    dec.seek(start).unwrap_or_else(|e| panic!("{name}: {e}"));
                }
                let mut pcm = Vec::new();
                let mut packets = 0;
                let mut frames = 0;
                let mut power = [0.0_f64; 2];
                let mut crossings = [0; 2];
                let mut positive = [false; 2];
                while dec.decode_next_packet(&mut pcm).unwrap() == DecodeStatus::Progress {
                    packets += 1;
                    assert!(packets <= 1024, "{name}: decoder did not reach EOF");
                    assert!(frames < 36_000, "{name}: excess samples");
                    for frame in pcm.as_chunks::<2>().0 {
                        for ch in 0..2 {
                            power[ch] += f64::from(frame[ch]).powi(2);
                            // Hysteresis excludes low-level padding and codec noise.
                            if frame[ch] > 0.02 && !positive[ch] {
                                crossings[ch] += 1;
                                positive[ch] = true;
                            } else if frame[ch] < -0.02 {
                                positive[ch] = false;
                            }
                        }
                        frames += 1;
                    }
                }
                eprintln!("{name} @ {start} us: {frames} frames, {crossings:?} cycles");
                let expected = if start == 0 { 30_720_i32 } else { 15_360 };
                assert!(expected.abs_diff(frames) < 2_500, "{name}");
                if matches!(name, "alac.caf" | "flac.mka") {
                    assert_eq!(frames, expected, "{name}");
                }
                for (ch, period) in [128, 64].into_iter().enumerate() {
                    assert!(
                        (0.001..0.003).contains(&(power[ch] / f64::from(frames))),
                        "{name}"
                    );
                    assert!((expected / period).abs_diff(crossings[ch]) < 30, "{name}");
                }
            }
        }
    }

    #[test]
    fn resampler_44100_to_48000() {
        let mut rs = LinearResampler::new(44_100, 48_000);
        let mut out = Vec::new();
        // 1 секунда 44.1 кГц стерео.
        let frames = 44_100;
        let stereo: Vec<f32> = (0..frames).flat_map(|i| [i as f32, i as f32]).collect();
        rs.push(&stereo, &mut out);
        rs.finish(&mut out);
        assert_eq!(out.len() / 2, 48_000);
        // Значения монотонны и в пределах исходного диапазона.
        assert!(out.iter().all(|s| *s >= 0.0 && *s <= 44_100.0));
    }

    #[test]
    fn resampler_reset_clears_state() {
        let mut rs = LinearResampler::new(44_100, 48_000);
        let mut out = Vec::new();
        rs.push(&[1.0, 2.0, 3.0, 4.0], &mut out);
        rs.reset();
        let mut out2 = Vec::new();
        rs.push(&[1.0, 2.0, 3.0, 4.0], &mut out2);
        assert_eq!(out, out2, "после reset выдача повторяется с чистого листа");
    }

    #[test]
    fn downmix_mono_duplicates() {
        let mut out = Vec::new();
        downmix_to_stereo(&[0.5, 0.6], &CHANNEL_LAYOUT_MONO, &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.6, 0.6]);
    }

    #[test]
    fn downmix_stereo_passthrough() {
        let mut out = Vec::new();
        downmix_to_stereo(&[0.1, 0.9, 0.2, 0.8], &CHANNEL_LAYOUT_STEREO, &mut out);
        assert_eq!(out, vec![0.1, 0.9, 0.2, 0.8]);
        downmix_to_stereo(
            &[f32::NAN, f32::INFINITY, 2.0, -2.0],
            &CHANNEL_LAYOUT_STEREO,
            &mut out,
        );
        assert_eq!(out, [0.0, 0.0, 1.0, -1.0]);
    }

    #[test]
    fn downmix_uses_speaker_positions_and_omits_lfe() {
        let mut out = Vec::new();
        downmix_to_stereo(
            &[0.0, 0.0, 0.0, 1.0, 0.5, -0.5],
            &CHANNEL_LAYOUT_5P1,
            &mut out,
        );
        assert_eq!(out, [0.25, -0.25]);
        let reversed = Channels::from(vec![
            ChannelLabel::Positioned(Position::FRONT_RIGHT),
            ChannelLabel::Positioned(Position::FRONT_LEFT),
        ]);
        downmix_to_stereo(&[0.3, 0.8], &reversed, &mut out);
        assert_eq!(out, [0.8, 0.3]);
        downmix_to_stereo(
            &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0],
            &CHANNEL_LAYOUT_5P1,
            &mut out,
        );
        assert_eq!(out, [std::f32::consts::FRAC_1_SQRT_2; 2]);
    }

    #[test]
    fn downmix_quad_folds_surrounds() {
        // FL=0.0, FR=0.0, RL=0.5, RR=0.5 -> +0.25 в каждый из фронтов.
        let mut out = Vec::new();
        downmix_to_stereo(&[0.0, 0.0, 0.5, 0.5], &Channels::Discrete(4), &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.25).abs() < 1e-6);
        assert!((out[1] - 0.25).abs() < 1e-6);
        // Ограничение по амплитуде.
        downmix_to_stereo(&[1.0, 1.0, 1.0, 1.0], &Channels::Discrete(4), &mut out);
        assert_eq!(out, vec![1.0, 1.0]);
    }

    #[test]
    fn natural_unsupported_error_message() {
        let err = AudioError::UnsupportedFormat("xyz".into());
        assert_eq!(err.to_string(), "неподдерживаемый аудиоформат: xyz");
    }

    /// Полный прогон FFmpeg-декодера (фолбэк-путь libavformat -> libavcodec ->
    /// swr): открытие WAV, декодирование до EOF, seek, продолжение.
    #[test]
    fn ffmpeg_wav_decode_and_seek() {
        let dir = std::env::temp_dir().join("koma-test-ffmpeg-wav");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sine.wav");
        write_wav(&path, 48_000, 3.0);

        let mut dec = FfmpegAudioDecoder::open(&path, 48_000).unwrap();
        assert_eq!(dec.sample_rate(), 48_000);
        let dur = dec.duration_us().expect("WAV даёт длительность");
        assert!((2.9..=3.1).contains(&(dur as f64 / 1.0e6)), "dur={dur}");

        let mut pcm = Vec::new();
        let mut total_frames = 0u64;
        while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
            assert_eq!(pcm.len() % 2, 0, "interleaved stereo");
            total_frames += (pcm.len() / 2) as u64;
        }
        // ~3 секунды на 48 кГц (допуск на padding декодера).
        assert!(
            (140_000..=148_000).contains(&total_frames),
            "кадров: {total_frames}"
        );

        // Seek в середину и продолжение декодирования до EOF.
        dec.seek(1_500_000).unwrap();
        let mut frames_after = 0u64;
        while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
            frames_after += (pcm.len() / 2) as u64;
        }
        assert!(
            (65_000..=80_000).contains(&frames_after),
            "кадров после seek: {frames_after}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_extract_cover_art() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.flac");
        let path = path.as_path();
        let mut dec = SymphoniaDecoder::open(path, 48_000).unwrap();
        let cover = dec.extract_cover_art();
        assert!(cover.is_some(), "обложка альбома должна быть извлечена");
        let data = cover.unwrap();
        assert!(!data.is_empty(), "байты обложки не должны быть пустыми");

        // Проверяем также прямой фоллбэк lofty
        let lofty_cover = extract_cover_with_lofty(path);
        assert!(lofty_cover.is_some(), "lofty должен извлечь обложку");
    }
}
