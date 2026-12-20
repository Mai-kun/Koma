//! Экспорт аудиофайла («Сохранить как…»).
//!
//! Инварианты:
//! 1. WAV (16 / 24 / 32f PCM) экспортируется на чистом Rust БЕЗ запуска FFmpeg.
//! 2. FLAC / MP3 / M4A (AAC) / OGG (Opus/Vorbis) экспортируются через ленивый FFmpeg
//!    (`FfmpegRuntime::get()`), который инициализируется ТОЛЬКО в момент экспорта в сжатый формат.
//! 3. Проверка доступных энкодеров в системе (WAV доступен всегда, остальные — по наличию в FFmpeg).
//! 4. Фоновый экспорт с отменой и прогрессом.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::audio::dsp::{DspProcessor, DspSharedParams};
use crate::audio::edit::{AudioEditState, apply_edits_to_pcm};
use crate::files::StagedFile;
use crate::media::ffmpeg_lazy::FfmpegRuntime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WavBitDepth {
    Pcm16,
    Pcm24,
    Float32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioExportFormat {
    Wav16,
    Wav24,
    Wav32Float,
    Flac,
    Mp3,
    Aac,
    Ogg,
}

impl AudioExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Wav16 | Self::Wav24 | Self::Wav32Float => "wav",
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
            Self::Aac => "m4a",
            Self::Ogg => "ogg",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Wav16 => "WAV 16-бит PCM",
            Self::Wav24 => "WAV 24-бит PCM",
            Self::Wav32Float => "WAV 32-бит Float",
            Self::Flac => "FLAC (Lossless)",
            Self::Mp3 => "MP3",
            Self::Aac => "M4A (AAC)",
            Self::Ogg => "OGG (Vorbis / Opus)",
        }
    }
}

/// Параметры экспорта аудио.
#[derive(Clone, Debug)]
pub struct AudioExportOptions {
    pub format: AudioExportFormat,
    pub bitrate_kbps: u32, // для MP3 / AAC / OGG (например 320, 256, 192, 128)
    pub edit: AudioEditState,
}

impl Default for AudioExportOptions {
    fn default() -> Self {
        Self {
            format: AudioExportFormat::Wav16,
            bitrate_kbps: 320,
            edit: AudioEditState::default(),
        }
    }
}

/// Проверка доступных энкодеров в системе.
/// WAV (16 / 24 / 32f) доступен ВСЕГДА (чистый Rust).
/// Сжатые форматы проверяются через ленивый FFmpeg.
pub fn get_available_export_formats() -> Vec<AudioExportFormat> {
    let mut list = vec![
        AudioExportFormat::Wav16,
        AudioExportFormat::Wav24,
        AudioExportFormat::Wav32Float,
    ];

    if FfmpegRuntime::get().is_ok() {
        use ffmpeg_sys_next as av;
        unsafe {
            // FLAC
            if !av::avcodec_find_encoder_by_name(c"flac".as_ptr()).is_null() {
                list.push(AudioExportFormat::Flac);
            }
            // MP3
            if !av::avcodec_find_encoder_by_name(c"libmp3lame".as_ptr()).is_null()
                || !av::avcodec_find_encoder_by_name(c"mp3".as_ptr()).is_null()
            {
                list.push(AudioExportFormat::Mp3);
            }
            // AAC
            if !av::avcodec_find_encoder_by_name(c"aac".as_ptr()).is_null() {
                list.push(AudioExportFormat::Aac);
            }
            // OGG / Vorbis / Opus
            if !av::avcodec_find_encoder_by_name(c"libvorbis".as_ptr()).is_null()
                || !av::avcodec_find_encoder_by_name(c"vorbis".as_ptr()).is_null()
                || !av::avcodec_find_encoder_by_name(c"libopus".as_ptr()).is_null()
                || !av::avcodec_find_encoder_by_name(c"opus".as_ptr()).is_null()
            {
                list.push(AudioExportFormat::Ogg);
            }
        }
    }

    list
}

/// Запись RIFF/WAVE заголовка и PCM-сэмплов в поток (чистый Rust, без FFmpeg).
pub fn write_wav_stream<W: Write>(
    writer: &mut W,
    pcm: &[f32],
    sample_rate: u32,
    channels: u16,
    bit_depth: WavBitDepth,
) -> Result<(), io::Error> {
    let bytes_per_sample: u32 = match bit_depth {
        WavBitDepth::Pcm16 => 2,
        WavBitDepth::Pcm24 => 3,
        WavBitDepth::Float32 => 4,
    };
    let bits_per_sample = bytes_per_sample * 8;
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "некорректный размер WAV");
    if channels == 0 || sample_rate == 0 || !pcm.len().is_multiple_of(channels as usize) {
        return Err(invalid());
    }
    let block_align = channels
        .checked_mul(bytes_per_sample as u16)
        .ok_or_else(invalid)?;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(invalid)?;
    let data_len = u32::try_from(pcm.len())
        .ok()
        .and_then(|n| n.checked_mul(bytes_per_sample))
        .ok_or_else(invalid)?;
    let riff_len = data_len.checked_add(36).ok_or_else(invalid)?;

    let format_tag: u16 = match bit_depth {
        WavBitDepth::Pcm16 | WavBitDepth::Pcm24 => 1, // WAVE_FORMAT_PCM
        WavBitDepth::Float32 => 3,                    // WAVE_FORMAT_IEEE_FLOAT
    };

    // RIFF chunk descriptor
    writer.write_all(b"RIFF")?;
    writer.write_all(&riff_len.to_le_bytes())?;
    writer.write_all(b"WAVE")?;

    // "fmt " sub-chunk
    writer.write_all(b"fmt ")?;
    writer.write_all(&16_u32.to_le_bytes())?; // Subchunk1Size for PCM = 16
    writer.write_all(&format_tag.to_le_bytes())?;
    writer.write_all(&channels.to_le_bytes())?;
    writer.write_all(&sample_rate.to_le_bytes())?;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&block_align.to_le_bytes())?;
    writer.write_all(&(bits_per_sample as u16).to_le_bytes())?;

    // "data" sub-chunk
    writer.write_all(b"data")?;
    writer.write_all(&data_len.to_le_bytes())?;

    // Payload
    match bit_depth {
        WavBitDepth::Pcm16 => {
            for &s in pcm {
                let clamped = s.clamp(-1.0, 1.0);
                let val = (clamped * 32767.0).round() as i16;
                writer.write_all(&val.to_le_bytes())?;
            }
        }
        WavBitDepth::Pcm24 => {
            for &s in pcm {
                let clamped = s.clamp(-1.0, 1.0);
                let val = (clamped * 8388607.0).round() as i32;
                let b = val.to_le_bytes();
                writer.write_all(&[b[0], b[1], b[2]])?;
            }
        }
        WavBitDepth::Float32 => {
            for &s in pcm {
                writer.write_all(&s.to_le_bytes())?;
            }
        }
    }

    writer.flush()?;
    Ok(())
}

/// Запись PCM данных в файл WAV.
#[cfg(test)]
pub fn write_wav_file(
    path: &Path,
    pcm: &[f32],
    sample_rate: u32,
    channels: u16,
    bit_depth: WavBitDepth,
) -> Result<(), anyhow::Error> {
    StagedFile::write(path, |file, _| {
        write_wav_stream(
            &mut BufWriter::new(file),
            pcm,
            sample_rate,
            channels,
            bit_depth,
        )?;
        Ok(())
    })?
    .publish_new(path)?;
    Ok(())
}

/// Декодирование фрагмента аудиофайла в память (стерео interleaved PCM)
/// с применением Trim [start..end].
pub fn decode_audio_slice(
    source_path: &Path,
    trim_start_sec: f64,
    trim_end_sec: f64,
    cancel_flag: &AtomicBool,
    on_progress: impl Fn(f32),
) -> anyhow::Result<(Vec<f32>, u32, u16)> {
    use symphonia::core::codecs::CodecParameters;
    use symphonia::core::codecs::audio::AudioDecoderOptions;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::units::Time;

    let file = File::open(source_path)?;
    let mut hint = Hint::new();
    if let Some(ext) = source_path.extension() {
        hint.with_extension(&ext.to_string_lossy());
    }

    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut reader = symphonia::default::get_probe().probe(
        &hint,
        mss,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;

    let track = reader
        .tracks()
        .iter()
        .find(|t| matches!(t.codec_params, Some(CodecParameters::Audio(_))))
        .ok_or_else(|| anyhow::anyhow!("нет аудиодорожки"))?
        .clone();

    let track_id = track.id;
    let codec_params = match track.codec_params {
        Some(CodecParameters::Audio(p)) => p,
        _ => return Err(anyhow::anyhow!("не аудиодорожка")),
    };

    let sample_rate = codec_params.sample_rate.unwrap_or(44100);
    let channels = codec_params
        .channels
        .as_ref()
        .map(|c| c.count() as u16)
        .unwrap_or(2);

    anyhow::ensure!(channels > 0 && sample_rate > 0, "некорректный аудиоформат");
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())?;

    // Если trim_start > 0, перемотать близко к началу
    let mut seek_target = None;
    if trim_start_sec > 0.05 && track.time_base.is_some() {
        let seek_time = Time::from_nanos_u64((trim_start_sec * 1_000_000_000.0) as u64);
        let reached = reader.seek(
            symphonia::core::formats::SeekMode::Accurate,
            symphonia::core::formats::SeekTo::Time {
                time: seek_time,
                track_id: Some(track_id),
            },
        )?;
        seek_target = Some(reached.required_ts);
        decoder.reset();
    }

    let mut all_pcm = Vec::new();
    let mut packet_pcm = Vec::new();
    let start_frame = (trim_start_sec * sample_rate as f64).round() as u64;
    let end_frame = if trim_end_sec > trim_start_sec {
        (trim_end_sec * sample_rate as f64).round() as u64
    } else {
        u64::MAX
    };

    let mut current_frame = 0u64;
    let expected_frames = if end_frame < u64::MAX {
        end_frame.saturating_sub(start_frame).max(1)
    } else {
        sample_rate as u64 * 180 // фолбэк для прогресса ~3 мин
    };

    while let Some(packet) = reader.next_packet()? {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(anyhow::anyhow!("экспорт отменён пользователем"));
        }
        if packet.track_id != track_id {
            continue;
        }

        let decoded = decoder.decode(&packet)?;

        packet_pcm.clear();
        decoded.copy_to_vec_interleaved::<f32>(&mut packet_pcm);
        let packet_frames = (packet_pcm.len() / channels as usize) as u64;

        if let (Some(target), Some(tb)) = (seek_target, track.time_base) {
            let ticks = target.get().saturating_sub(packet.pts.get()).max(0) as u128;
            let skip = (ticks * u128::from(tb.numer.get()) * u128::from(sample_rate))
                .div_ceil(u128::from(tb.denom.get()));
            if skip >= u128::from(packet_frames) {
                continue;
            }
            current_frame = start_frame.saturating_sub(skip as u64);
            seek_target = None;
        }
        if current_frame + packet_frames <= start_frame {
            current_frame += packet_frames;
            continue;
        }

        let frame_offset = start_frame.saturating_sub(current_frame) as usize;
        let pcm_offset = frame_offset * channels as usize;

        if current_frame + packet_frames >= end_frame {
            let frames_needed = end_frame.saturating_sub(current_frame.max(start_frame)) as usize;
            let samples_needed = frames_needed * channels as usize;
            if pcm_offset < packet_pcm.len() {
                let take = (packet_pcm.len() - pcm_offset).min(samples_needed);
                all_pcm.extend_from_slice(&packet_pcm[pcm_offset..pcm_offset + take]);
            }
            break;
        }

        if pcm_offset < packet_pcm.len() {
            all_pcm.extend_from_slice(&packet_pcm[pcm_offset..]);
        }
        current_frame += packet_frames;

        let frames_decoded = (all_pcm.len() / channels as usize) as u64;
        let progress = (frames_decoded as f32 / expected_frames as f32).clamp(0.0, 0.95);
        on_progress(progress * 0.7); // 0..70% на декодирование
    }

    Ok((all_pcm, sample_rate, channels))
}

/// Запуск процесса экспорта аудио в фоновом потоке.
pub fn export_audio_async<P, C>(
    source_path: PathBuf,
    target_path: PathBuf,
    options: AudioExportOptions,
    dsp_params: Arc<DspSharedParams>,
    cancel_flag: Arc<AtomicBool>,
    on_progress: P,
    on_complete: C,
) where
    P: Fn(f32) + Send + 'static,
    C: FnOnce(Result<(), String>) + Send + 'static,
{
    std::thread::Builder::new()
        .name("audio-export".into())
        .spawn(move || {
            let res = (|| -> anyhow::Result<()> {
                anyhow::ensure!(
                    target_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case(options.format.extension())),
                    "Для этого формата укажите расширение .{}",
                    options.format.extension()
                );
                anyhow::ensure!(
                    !target_path.try_exists()?,
                    "Файл уже существует. Выберите новое имя"
                );
                // 1. Декодирование фрагмента
                let (mut pcm, sample_rate, channels) = decode_audio_slice(
                    &source_path,
                    options.edit.trim_start_sec,
                    options.edit.trim_end_sec,
                    &cancel_flag,
                    &on_progress,
                )?;

                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!("экспорт отменён"));
                }

                // 2. Применение неразрушающих правок (Fade In/Out, Gain)
                apply_edits_to_pcm(&mut pcm, sample_rate, channels, &options.edit);

                // 3. Опционально применение EQ и скорости
                if options.edit.include_eq_and_speed && channels == 2 {
                    let mut dsp = DspProcessor::new(sample_rate);
                    dsp.set_sample_rate(sample_rate, &dsp_params);
                    let mut dsp_out = Vec::with_capacity(pcm.len());
                    dsp.process_packet(&pcm, &mut dsp_out, &dsp_params);
                    dsp.finish(&mut dsp_out, &dsp_params);
                    if !dsp_out.is_empty() {
                        pcm = dsp_out;
                    }
                }

                on_progress(0.8);

                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!("экспорт отменён"));
                }

                // 4. Запись в целевой формат
                anyhow::ensure!(!pcm.is_empty(), "нет аудиоданных");
                let mut stage = StagedFile::write(&target_path, |file, temporary| {
                    match options.format {
                        AudioExportFormat::Wav16
                        | AudioExportFormat::Wav24
                        | AudioExportFormat::Wav32Float => {
                            let depth = match options.format {
                                AudioExportFormat::Wav16 => WavBitDepth::Pcm16,
                                AudioExportFormat::Wav24 => WavBitDepth::Pcm24,
                                _ => WavBitDepth::Float32,
                            };
                            write_wav_stream(
                                &mut BufWriter::new(file),
                                &pcm,
                                sample_rate,
                                channels,
                                depth,
                            )?;
                        }
                        AudioExportFormat::Flac
                        | AudioExportFormat::Mp3
                        | AudioExportFormat::Aac
                        | AudioExportFormat::Ogg => {
                            // Инициализируем ленивый FFmpeg
                            FfmpegRuntime::get()
                                .map_err(|e| anyhow::anyhow!("FFmpeg runtime error: {e}"))?;

                            // Пишем временный WAV в pipe процесса ffmpeg
                            let mut wav_bytes = Vec::new();
                            write_wav_stream(
                                &mut wav_bytes,
                                &pcm,
                                sample_rate,
                                channels,
                                WavBitDepth::Pcm16,
                            )?;

                            let mut cmd = Command::new("ffmpeg");
                            cmd.arg("-y").arg("-f").arg("wav").arg("-i").arg("-"); // читаем из stdin

                            match options.format {
                                AudioExportFormat::Flac => {
                                    cmd.arg("-c:a").arg("flac");
                                }
                                AudioExportFormat::Mp3 => {
                                    cmd.arg("-c:a")
                                        .arg("libmp3lame")
                                        .arg("-b:a")
                                        .arg(format!("{}k", options.bitrate_kbps));
                                }
                                AudioExportFormat::Aac => {
                                    cmd.arg("-c:a")
                                        .arg("aac")
                                        .arg("-b:a")
                                        .arg(format!("{}k", options.bitrate_kbps));
                                }
                                AudioExportFormat::Ogg => {
                                    cmd.arg("-c:a")
                                        .arg("libvorbis")
                                        .arg("-b:a")
                                        .arg(format!("{}k", options.bitrate_kbps));
                                }
                                _ => {}
                            }

                            let muxer = if options.format == AudioExportFormat::Aac {
                                "ipod"
                            } else {
                                options.format.extension()
                            };
                            cmd.arg("-f")
                                .arg(muxer)
                                .arg(std::path::absolute(temporary)?);
                            cmd.stdin(Stdio::piped())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null());

                            let mut child = cmd.spawn()?;
                            let mut stdin = child
                                .stdin
                                .take()
                                .ok_or_else(|| io::Error::other("нет канала для FFmpeg"))?;
                            // Closing the child releases a blocked pipe writer on cancellation.
                            let status = std::thread::scope(|scope| -> anyhow::Result<_> {
                                let writer = scope.spawn(move || stdin.write_all(&wav_bytes));
                                let status = loop {
                                    match child.try_wait() {
                                        Ok(Some(status)) => break status,
                                        Ok(None) if !cancel_flag.load(Ordering::Acquire) => {
                                            std::thread::park_timeout(
                                                std::time::Duration::from_millis(50),
                                            )
                                        }
                                        result => {
                                            let _ = child.kill();
                                            let _ = child.wait();
                                            result?;
                                            anyhow::bail!("экспорт отменён");
                                        }
                                    }
                                };
                                writer
                                    .join()
                                    .map_err(|_| io::Error::other("сбой записи FFmpeg"))??;
                                Ok(status)
                            })?;
                            if !status.success() {
                                return Err(anyhow::anyhow!(
                                    "ffmpeg завершился с кодом {:?}",
                                    status.code()
                                ));
                            }
                        }
                    }

                    Ok(())
                })?;
                anyhow::ensure!(!cancel_flag.load(Ordering::Relaxed), "экспорт отменён");
                stage.publish_new(&target_path)?;
                on_progress(1.0);
                Ok(())
            })();

            on_complete(res.map_err(|e| e.to_string()));
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_never_overwrites_or_publishes_invalid_input() {
        let dir = crate::files::test_dir();
        let path = dir.join("song.wav");
        assert!(write_wav_file(&path, &[0.0], 48000, 2, WavBitDepth::Pcm16).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::write(&path, b"existing").unwrap();
        assert!(write_wav_file(&path, &[0.0; 2], 48000, 2, WavBitDepth::Pcm16).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trim_starts_at_selected_sample() {
        let dir = crate::files::test_dir();
        let path = dir.join("slice.wav");
        let pcm: Vec<_> = (0..48000).map(|i| i as f32 / 48000.0).collect();
        write_wav_file(&path, &pcm, 48000, 1, WavBitDepth::Pcm16).unwrap();
        for start in [0.04, 0.217] {
            let (out, _, _) =
                decode_audio_slice(&path, start, start + 0.01, &AtomicBool::new(false), |_| {})
                    .unwrap();
            assert_eq!(out.len(), 480);
            assert!(
                (out[0] - start as f32).abs() < 0.0001,
                "{start}: {}",
                out[0]
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_write_wav_16_header_and_data() {
        let pcm = vec![0.0_f32, 0.5, -0.5, 1.0]; // 2 кадра стерео
        let mut out = Vec::new();
        write_wav_stream(&mut out, &pcm, 44100, 2, WavBitDepth::Pcm16).unwrap();

        // Проверяем RIFF заголовок (44 байта)
        assert_eq!(&out[0..4], b"RIFF");
        assert_eq!(&out[8..12], b"WAVE");
        assert_eq!(&out[12..16], b"fmt ");
        assert_eq!(&out[36..40], b"data");

        // Длина data = 4 сэмпла * 2 байта = 8 байт
        let data_len = u32::from_le_bytes(out[40..44].try_into().unwrap());
        assert_eq!(data_len, 8);
        assert_eq!(out.len(), 44 + 8);

        // Проверка format tag (PCM = 1)
        let fmt_tag = u16::from_le_bytes(out[20..22].try_into().unwrap());
        assert_eq!(fmt_tag, 1);

        // Проверка channels = 2
        let ch = u16::from_le_bytes(out[22..24].try_into().unwrap());
        assert_eq!(ch, 2);

        // Проверка sample rate = 44100
        let sr = u32::from_le_bytes(out[24..28].try_into().unwrap());
        assert_eq!(sr, 44100);
    }

    #[test]
    fn test_write_wav_32_float_header() {
        let pcm = vec![0.1_f32, -0.2];
        let mut out = Vec::new();
        write_wav_stream(&mut out, &pcm, 48000, 1, WavBitDepth::Float32).unwrap();

        // IEEE Float format tag = 3
        let fmt_tag = u16::from_le_bytes(out[20..22].try_into().unwrap());
        assert_eq!(fmt_tag, 3);

        // Длина data = 2 сэмпла * 4 байта = 8 байт
        let data_len = u32::from_le_bytes(out[40..44].try_into().unwrap());
        assert_eq!(data_len, 8);
    }
}
