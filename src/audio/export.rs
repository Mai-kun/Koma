//! Экспорт аудиофайла («Сохранить как…»).
//!
//! Инварианты:
//! 1. WAV (16 / 24 / 32f PCM) экспортируется на чистом Rust БЕЗ запуска FFmpeg.
//! 2. Сжатые форматы проверяются и записываются одной программой ffmpeg.
//! 3. Для вывода используем уже открытый файл, без повторного открытия по пути.
//! 4. Фоновый экспорт с отменой и прогрессом.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::audio::dsp::{DspProcessor, DspSharedParams};
use crate::audio::edit::{AudioEditState, apply_edits_to_pcm};
use crate::files::{FileVersion, StagedFile};

pub(crate) const SYSTEM_AAC: bool = cfg!(all(windows, feature = "windows-system-codecs"));
pub(crate) const AAC_ENCODER: &str = if SYSTEM_AAC { "aac_mf" } else { "aac" };

/// The MF wrapper picks a *nearby* media type if the requested bitrate is
/// unsupported. Stereo 64k can even switch to HE-AAC and shift the timeline.
pub(crate) fn check_aac(rate: u32, channels: u64, kbps: u32) -> anyhow::Result<()> {
    if SYSTEM_AAC {
        anyhow::ensure!(
            matches!(rate, 44_100 | 48_000) && matches!(channels, 1 | 2),
            "AAC Windows требует моно или стерео 44,1 или 48 кГц. Выберите WAV или FLAC."
        );
        anyhow::ensure!(
            matches!(kbps, 96 | 128 | 160 | 192)
                || (channels == 1 && kbps == 64)
                || (channels == 2 && matches!(kbps, 256 | 320)),
            "Для AAC Windows выберите 96, 128, 160 или 192 кбит/с. Для моно также доступно 64, для стерео — 256 или 320."
        );
    }
    Ok(())
}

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
            Self::Aac if SYSTEM_AAC => "M4A (AAC Windows, моно до 192 кбит/с)",
            Self::Aac => "M4A (AAC)",
            Self::Ogg => "OGG (Vorbis / Opus)",
        }
    }
}

/// Параметры экспорта аудио.
#[derive(Clone, Debug)]
pub struct AudioExportOptions {
    pub source_version: Option<FileVersion>,
    pub format: AudioExportFormat,
    pub bitrate_kbps: u32, // для MP3 / AAC / OGG (например 320, 256, 192, 128)
    pub edit: AudioEditState,
}

impl Default for AudioExportOptions {
    fn default() -> Self {
        Self {
            source_version: None,
            format: AudioExportFormat::Wav16,
            bitrate_kbps: 320,
            edit: AudioEditState::default(),
        }
    }
}

fn ffmpeg(dir: &Path) -> Command {
    let mut command = crate::paths::background_command(crate::export_tools::binary(dir, "ffmpeg"));
    command.args(["-hide_banner", "-nostdin"]);
    command
}

fn cli_listing(dir: &Path, option: &str) -> io::Result<String> {
    let result = ffmpeg(dir).arg(option).output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg {option}: {}",
            result.status
        )));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

fn compressed_formats(
    encoders: &str,
    muxers: &str,
    protocols: &str,
) -> Vec<(AudioExportFormat, &'static str, &'static str)> {
    let mut formats = vec![];
    // fd: keeps the staged handle seekable for M4A, FLAC and MP3 headers.
    if !protocols
        .split_once("Output:")
        .is_some_and(|(_, output)| output.split_whitespace().any(|name| name == "fd"))
    {
        return formats;
    }
    let has_encoder = |encoder| {
        encoders.lines().any(|line| {
            let mut columns = line.split_whitespace();
            columns
                .next()
                .is_some_and(|flags| flags.starts_with('A') && !flags.contains('X'))
                && columns.next() == Some(encoder)
        })
    };
    for (format, encoder, muxer) in [
        (AudioExportFormat::Flac, "flac", "flac"),
        (AudioExportFormat::Mp3, "libmp3lame", "mp3"),
        (AudioExportFormat::Aac, AAC_ENCODER, "ipod"),
        (
            AudioExportFormat::Ogg,
            if has_encoder("libopus") {
                "libopus"
            } else {
                "libvorbis"
            },
            "ogg",
        ),
    ] {
        if has_encoder(encoder)
            && muxers
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(muxer))
        {
            formats.push((format, encoder, muxer));
        }
    }
    formats
}

fn cli_formats(dir: &Path) -> io::Result<Vec<(AudioExportFormat, &'static str, &'static str)>> {
    Ok(compressed_formats(
        &cli_listing(dir, "-encoders")?,
        &cli_listing(dir, "-muxers")?,
        &cli_listing(dir, "-protocols")?,
    ))
}

pub fn get_available_export_formats() -> Vec<AudioExportFormat> {
    let mut formats = vec![
        AudioExportFormat::Wav16,
        AudioExportFormat::Wav24,
        AudioExportFormat::Wav32Float,
    ];
    // The Windows system profile also decodes a trial with the verified
    // sibling ffprobe, so require a pair before starting either executable.
    match crate::export_tools::locate(SYSTEM_AAC).and_then(|dir| {
        let mut available = cli_formats(&dir)?;
        if SYSTEM_AAC
            && available
                .iter()
                .any(|(format, _, _)| *format == AudioExportFormat::Aac)
            && let Err(err) =
                crate::video_export::Tools::from_dir(&dir).trial_aac(&Default::default())
        {
            tracing::warn!(%err, "Проверка AAC Windows не пройдена");
            available.retain(|(format, _, _)| *format != AudioExportFormat::Aac);
        }
        Ok(available)
    }) {
        Ok(available) => formats.extend(available.into_iter().map(|(format, _, _)| format)),
        Err(err) => tracing::warn!(%err, "ffmpeg CLI unavailable for compressed export"),
    }
    formats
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
    let padding = data_len % 2;
    let riff_len = data_len.checked_add(36 + padding).ok_or_else(invalid)?;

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

    if padding != 0 {
        writer.write_all(&[0])?;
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

/// Analyze the selected source samples with fades and without existing gain.
pub fn selection_gain(
    path: &Path,
    mut edit: AudioEditState,
    cancel: &AtomicBool,
) -> anyhow::Result<f32> {
    let (mut samples, rate, channels) =
        decode_audio_slice(path, edit.trim_start_sec, edit.trim_end_sec, cancel, |_| {})?;
    anyhow::ensure!(!samples.is_empty(), "Пустое выделение");
    edit.gain_db = 0.0;
    apply_edits_to_pcm(&mut samples, rate, channels, &edit);
    Ok(super::edit::compute_normalization_gain(
        super::edit::find_peak_amplitude(&samples),
    ))
}

const MAX_SAMPLES: u64 = 64 * 1024 * 1024;

/// Декодирование исходных кадров [start..end) в interleaved f32 PCM.
pub fn decode_audio_slice(
    source_path: &Path,
    trim_start_sec: f64,
    trim_end_sec: f64,
    cancel_flag: &AtomicBool,
    on_progress: impl Fn(f32),
) -> anyhow::Result<(Vec<f32>, u32, u16)> {
    anyhow::ensure!(
        trim_start_sec.is_finite()
            && trim_start_sec >= 0.0
            && trim_end_sec.is_finite()
            && trim_end_sec > trim_start_sec,
        "Некорректное выделение"
    );
    let check_cancel = || -> anyhow::Result<()> {
        anyhow::ensure!(
            !cancel_flag.load(Ordering::Relaxed),
            "экспорт отменён пользователем"
        );
        Ok(())
    };
    check_cancel()?;
    let mut source = super::pcm::Source::open(source_path)?;
    let (rate, channels) = source.edit_format()?;
    let mut skip = (trim_start_sec * f64::from(rate)).round() as u64;
    let count = ((trim_end_sec * f64::from(rate)).round() as u64).saturating_sub(skip);
    anyhow::ensure!(count > 0, "Пустое выделение");
    anyhow::ensure!(
        count <= MAX_SAMPLES / u64::from(channels),
        "Слишком длинное выделение (лимит PCM 256 МиБ)"
    );
    check_cancel()?;
    if source.seek(trim_start_sec)? {
        skip = 0;
    }
    let channels_per_frame = usize::from(channels);
    let limit = count as usize * channels_per_frame;
    let mut pcm = Vec::new();
    let mut packet = Vec::new();
    while pcm.len() < limit {
        check_cancel()?;
        if !source.read(&mut packet)? {
            break;
        }
        let drop_frames = skip.min((packet.len() / channels_per_frame) as u64);
        skip -= drop_frames;
        let next = &packet[drop_frames as usize * channels_per_frame..];
        if !next.is_empty() {
            pcm.extend_from_slice(&next[..next.len().min(limit - pcm.len())]);
            on_progress((pcm.len() as f32 / limit as f32).min(0.95) * 0.7);
        }
    }
    check_cancel()?;
    Ok((pcm, rate, channels))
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
) -> io::Result<()>
where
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
                let source_version = match options.source_version {
                    Some(version) => {
                        version.verify(&source_path)?;
                        version
                    }
                    None => FileVersion::read(&source_path)?,
                };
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
                if options.format == AudioExportFormat::Aac {
                    check_aac(sample_rate, u64::from(channels), options.bitrate_kbps)?;
                }
                apply_edits_to_pcm(&mut pcm, sample_rate, channels, &options.edit);

                // 3. Опционально применение EQ и скорости
                if options.edit.include_eq_and_speed {
                    anyhow::ensure!(channels == 2, "Для эффектов EQ и скорости требуется стерео");
                    let mut dsp = DspProcessor::new(sample_rate);
                    dsp.set_sample_rate(sample_rate, &dsp_params);
                    const MAX_SAMPLES: usize = 64 * 1024 * 1024;
                    let estimated =
                        (pcm.len() as f64 / f64::from(dsp_params.speed())).ceil() as usize;
                    anyhow::ensure!(estimated <= MAX_SAMPLES, "Результат превышает 256 МиБ PCM");
                    let mut dsp_out = Vec::new();
                    dsp_out.try_reserve_exact(estimated)?;
                    for chunk in pcm.chunks(8192) {
                        anyhow::ensure!(!cancel_flag.load(Ordering::Relaxed), "экспорт отменён");
                        dsp.process_packet(chunk, &mut dsp_out, &dsp_params);
                    }
                    dsp.finish(&mut dsp_out, &dsp_params);
                    pcm = dsp_out;
                }

                on_progress(0.8);

                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!("экспорт отменён"));
                }

                // 4. Запись в целевой формат
                anyhow::ensure!(!pcm.is_empty(), "нет аудиоданных");
                let mut stage = StagedFile::write(&target_path, |file, stage_path| {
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
                            let dir = crate::export_tools::locate(SYSTEM_AAC)?;
                            let (_, encoder, muxer) = cli_formats(&dir)?
                                .into_iter()
                                .find(|(format, _, _)| *format == options.format)
                                .ok_or_else(|| anyhow::anyhow!("Энкодер ffmpeg недоступен"))?;
                            let mut cmd = ffmpeg(&dir);
                            cmd.args(["-v", "error", "-f", "wav", "-i", "pipe:0", "-c:a", encoder]);
                            if options.format != AudioExportFormat::Flac {
                                cmd.arg("-b:a").arg(format!("{}k", options.bitrate_kbps));
                            }
                            cmd.args(["-f", muxer, "fd:"])
                                .stdin(Stdio::piped())
                                .stdout(Stdio::from(file.try_clone()?))
                                .stderr(Stdio::null());

                            let mut child = cmd.spawn()?;
                            let stdin = child
                                .stdin
                                .take()
                                .ok_or_else(|| io::Error::other("нет канала для FFmpeg"))?;
                            // Closing the child releases a blocked pipe writer on cancellation.
                            let status = std::thread::scope(|scope| -> anyhow::Result<_> {
                                let writer =
                                    match std::thread::Builder::new().spawn_scoped(scope, || {
                                        write_wav_stream(
                                            &mut BufWriter::new(stdin),
                                            &pcm,
                                            sample_rate,
                                            channels,
                                            WavBitDepth::Float32,
                                        )
                                    }) {
                                        Ok(writer) => writer,
                                        Err(error) => {
                                            let _ = child.kill();
                                            let _ = child.wait();
                                            return Err(error.into());
                                        }
                                    };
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
                            anyhow::ensure!(file.metadata()?.len() > 0, "ffmpeg не записал данные");
                            if !status.success() {
                                return Err(anyhow::anyhow!(
                                    "ffmpeg завершился с кодом {:?}",
                                    status.code()
                                ));
                            }
                            if SYSTEM_AAC && options.format == AudioExportFormat::Aac {
                                crate::video_export::Tools::from_dir(&dir).verify_aac(
                                    stage_path,
                                    sample_rate,
                                    channels,
                                    &Default::default(),
                                )?;
                            }
                        }
                    }

                    Ok(())
                })?;
                anyhow::ensure!(!cancel_flag.load(Ordering::Relaxed), "экспорт отменён");
                source_version.verify(&source_path)?;
                anyhow::ensure!(!cancel_flag.load(Ordering::Relaxed), "экспорт отменён");
                stage.publish_new(&target_path)?;
                on_progress(1.0);
                Ok(())
            })();

            on_complete(res.map_err(|e| e.to_string()));
        })
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export_fixture(
        source: &Path,
        target: &Path,
        format: AudioExportFormat,
        cancel: bool,
        change: bool,
    ) -> Result<(), String> {
        let options = AudioExportOptions {
            source_version: Some(FileVersion::read(source).unwrap()),
            format,
            bitrate_kbps: 128,
            edit: AudioEditState {
                trim_end_sec: 0.1,
                ..Default::default()
            },
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let change_path = source.to_owned();
        export_audio_async(
            source.to_owned(),
            target.to_owned(),
            options,
            DspSharedParams::new(),
            Arc::new(AtomicBool::new(cancel)),
            move |progress| {
                if change && progress >= 0.8 {
                    std::fs::write(&change_path, b"changed").unwrap();
                }
            },
            move |result| tx.send(result).unwrap(),
        )
        .unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap()
    }

    #[test]
    fn cancelled_and_changed_sources_leave_no_export() {
        let dir = crate::files::test_dir();
        let source = dir.join("source.wav");
        let target = dir.join("export.wav");
        write_wav_file(&source, &[0.1; 9600], 48000, 2, WavBitDepth::Pcm16).unwrap();
        for (cancel, change) in [(true, false), (false, true)] {
            assert!(
                export_fixture(&source, &target, AudioExportFormat::Wav16, cancel, change).is_err()
            );
            assert!(!target.exists());
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        }
        assert_eq!(std::fs::read(source).unwrap(), b"changed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires ffmpeg CLI with compressed audio support"]
    fn export_all_advertised_formats() {
        let dir = crate::files::test_dir();
        let source = dir.join("source.wav");
        write_wav_file(&source, &[0.1; 9600], 48000, 2, WavBitDepth::Pcm16).unwrap();
        let formats = get_available_export_formats();
        assert!(formats.len() > 3);
        for format in formats {
            let target = dir.join(format!("экспорт-{format:?}.{}", format.extension()));
            export_fixture(&source, &target, format, false, false).unwrap();
            assert!(
                ffmpeg(&crate::export_tools::locate(SYSTEM_AAC).unwrap())
                    .args(["-v", "error", "-xerror", "-i"])
                    .arg(&target)
                    .args(["-map", "0:a:0", "-f", "null", "-"])
                    .status()
                    .unwrap()
                    .success()
            );
            eprintln!(
                "{format:?}: {} bytes",
                std::fs::metadata(target).unwrap().len()
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(all(windows, feature = "windows-system-codecs"))]
    fn mf_requires_lc_rates_and_ignores_builtin_aac() {
        assert!(compressed_formats(" A....D aac", " E ipod", "Output: fd").is_empty());
        assert_eq!(
            compressed_formats(" A....D aac_mf", " E ipod", "Output: fd"),
            [(AudioExportFormat::Aac, "aac_mf", "ipod")]
        );
        assert!(check_aac(48_000, 2, 64).is_err());
        assert!(check_aac(48_000, 1, 256).is_err());
        assert!(check_aac(44_100, 1, 192).is_ok());
        assert!(check_aac(48_000, 2, 320).is_ok());
        assert!(check_aac(32_000, 2, 128).is_err());
        assert!(check_aac(48_000, 6, 128).is_err());
    }

    #[test]
    fn cli_requires_matching_encoders_muxers_and_seekable_output() {
        let encoders =
            " A....D libopus Opus\n A....D aac AAC\n A..X.. vorbis experimental\n A....D mp3 other";
        let muxers = " E ogg Ogg\n E mp3 MP3";
        assert!(compressed_formats(encoders, muxers, "Input: fd Output: pipe").is_empty());
        assert_eq!(
            compressed_formats(encoders, muxers, "Output: fd"),
            [(AudioExportFormat::Ogg, "libopus", "ogg")]
        );
        assert_eq!(
            compressed_formats(" A....D libvorbis", muxers, "Output: fd"),
            [(AudioExportFormat::Ogg, "libvorbis", "ogg")]
        );
    }

    #[test]
    fn wav24_pads_odd_data_without_counting_padding_as_audio() {
        let mut bytes = Vec::new();
        write_wav_stream(&mut bytes, &[1.0], 48000, 1, WavBitDepth::Pcm24).unwrap();
        assert_eq!(bytes.len(), 48);
        assert_eq!(&bytes[4..8], &40u32.to_le_bytes());
        assert_eq!(&bytes[40..44], &3u32.to_le_bytes());
        assert_eq!(&bytes[44..], &[255, 255, 127, 0]);
    }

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
    fn normalization_measures_both_channels_after_trim_and_fades() {
        let dir = crate::files::test_dir();
        let path = dir.join("peak.wav");
        let mut pcm = vec![0.0; 9600];
        pcm[0] = 1.0;
        pcm[960] = 1.0;
        pcm[4001] = -0.5;
        write_wav_file(&path, &pcm, 48000, 2, WavBitDepth::Float32).unwrap();
        let edit = AudioEditState {
            trim_start_sec: 0.01,
            trim_end_sec: 0.08,
            fade_in_sec: 0.01,
            gain_db: 8.0,
            ..Default::default()
        };
        let gain = selection_gain(&path, edit, &AtomicBool::new(false)).unwrap();
        assert!((gain - 5.9206).abs() < 0.001);
        assert!(decode_audio_slice(&path, 0.1, 0.1, &AtomicBool::new(false), |_| {}).is_err());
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
