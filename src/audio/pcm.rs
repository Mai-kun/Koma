//! Worker-only interleaved source PCM for waveform, peak analysis and export.
//! Playback has a separate downmix, resampler and device clock.
use std::{fs::File, path::Path};

use crate::media::audio_dec::FfmpegPcmSource;
use symphonia::core::{
    codecs::{
        CodecParameters,
        audio::{AudioDecoder, AudioDecoderOptions},
    },
    errors::Error,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, probe::Hint},
    io::{MediaSourceStream, MediaSourceStreamOptions},
    meta::MetadataOptions,
    units::{Time, TimeBase, Timestamp},
};

pub(super) enum Source {
    Symphonia(Symphonia),
    Fallback(Box<FfmpegPcmSource>),
}

pub(super) struct Symphonia {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    id: u32,
    time_base: Option<TimeBase>,
    seek: Option<Timestamp>,
    rate: u32,
    channels: u16,
}

impl Symphonia {
    fn open(path: &Path) -> Result<Self, Error> {
        let mut hint = Hint::new();
        if let Some(ext) = path.extension() {
            hint.with_extension(&ext.to_string_lossy());
        }
        let stream = MediaSourceStream::new(
            Box::new(File::open(path)?),
            MediaSourceStreamOptions::default(),
        );
        let reader = symphonia::default::get_probe().probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;
        let (track, params) = reader
            .tracks()
            .iter()
            .find_map(|track| {
                if let Some(CodecParameters::Audio(params)) = &track.codec_params {
                    Some((track, params))
                } else {
                    None
                }
            })
            .ok_or(Error::Unsupported("no audio track"))?;
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())?;
        Ok(Self {
            id: track.id,
            time_base: track.time_base,
            seek: None,
            rate: params.sample_rate.unwrap_or(0),
            channels: params
                .channels
                .as_ref()
                .and_then(|c| u16::try_from(c.count()).ok())
                .unwrap_or(0),
            decoder,
            reader,
        })
    }

    fn read(&mut self, pcm: &mut Vec<f32>) -> anyhow::Result<bool> {
        pcm.clear();
        let Some(packet) = self.reader.next_packet()? else {
            return Ok(false);
        };
        if packet.track_id != self.id {
            return Ok(true);
        }
        let decoded = self.decoder.decode(&packet)?;
        let rate = decoded.spec().rate();
        let channels = u16::try_from(decoded.spec().channels().count())?;
        anyhow::ensure!(
            channels > 0
                && rate > 0
                && (self.channels == 0 || self.channels == channels)
                && (self.rate == 0 || self.rate == rate),
            "Неверный или изменившийся формат PCM"
        );
        self.channels = channels;
        self.rate = rate;
        anyhow::ensure!(
            decoded.frames().saturating_mul(usize::from(channels)) <= 4 * 1024 * 1024,
            "oversized PCM packet"
        );
        decoded.copy_to_vec_interleaved::<f32>(pcm);
        if let (Some(target), Some(tb)) = (self.seek, self.time_base) {
            let ticks = target.get().saturating_sub(packet.pts.get()).max(0) as u128;
            let skip = (ticks * u128::from(tb.numer.get()) * u128::from(rate))
                .div_ceil(u128::from(tb.denom.get()));
            if skip >= decoded.frames() as u128 {
                pcm.clear();
            } else {
                pcm.drain(..skip as usize * usize::from(channels));
                self.seek = None;
            }
        }
        Ok(true)
    }
}

impl Source {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        match Symphonia::open(path) {
            Ok(reader) => Ok(Self::Symphonia(reader)),
            // Same boundary as playback, including AAC with system codecs.
            // Never reopen a partially decoded or damaged stream on errors.
            Err(Error::Unsupported(_)) => {
                Ok(Self::Fallback(Box::new(FfmpegPcmSource::open(path)?)))
            }
            Err(err) => Err(err.into()),
        }
    }

    pub fn format(&self) -> (u32, u16) {
        match self {
            Self::Symphonia(reader) => (reader.rate, reader.channels),
            Self::Fallback(reader) => reader.format(),
        }
    }

    /// The WAV bridge has no multichannel speaker mask. Do not silently
    /// downmix newly available sources or guess the destination order.
    pub fn edit_format(&self) -> anyhow::Result<(u32, u16)> {
        let (rate, channels) = self.format();
        anyhow::ensure!(rate > 0 && channels > 0, "Некорректный аудиоформат");
        anyhow::ensure!(
            !matches!(self, Self::Fallback(_)) || channels <= 2,
            "Для монтажа требуется моно или стерео. Многоканальные записи доступны для прослушивания."
        );
        Ok((rate, channels))
    }

    /// Retain accurate seeks on Symphonia. On fallback decode the prefix
    /// sequentially to preserve codec priming, overlap and exact frame cuts.
    pub fn seek(&mut self, start: f64) -> anyhow::Result<bool> {
        if let Self::Symphonia(source) = self
            && start > 0.05
            && source.time_base.is_some()
            // Matroska SimpleBlocks can lack durations. Symphonia's
            // accurate seek can then land after the requested sample.
            // Count decoded frames from the start for exact edits.
            && source.reader.format_info().format != symphonia::core::formats::well_known::FORMAT_ID_MKV
        {
            let reached = source.reader.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::from_nanos_u64((start * 1_000_000_000.0) as u64),
                    track_id: Some(source.id),
                },
            )?;
            source.seek = Some(reached.required_ts);
            source.decoder.reset();
            return Ok(true);
        }
        Ok(false)
    }

    /// Empty progress is allowed. Return to the caller between packets to
    /// check cancellation, including long runs of unrelated tracks.
    pub fn read(&mut self, pcm: &mut Vec<f32>) -> anyhow::Result<bool> {
        match self {
            Self::Symphonia(reader) => reader.read(pcm),
            Self::Fallback(reader) => Ok(reader.read(pcm)?),
        }
    }
}
