//! Расчёт и кэширование волновой формы (Waveform) аудиотрека.
//!
//! Инвариант: выполняется строго в фоне (`audio-waveform` поток), не блокируя
//! холодный старт и без инициализации FFmpeg для форматов, поддерживаемых `symphonia`.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

/// Точка волновой формы: минимальная и максимальная амплитуда (-1.0 .. 1.0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveformPoint {
    pub min: f32,
    pub max: f32,
}

impl Default for WaveformPoint {
    fn default() -> Self {
        Self { min: 0.0, max: 0.0 }
    }
}

static WAVEFORM_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Vec<WaveformPoint>>>>> = OnceLock::new();

fn get_cache() -> &'static Mutex<HashMap<PathBuf, Arc<Vec<WaveformPoint>>>> {
    WAVEFORM_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Получить кэшированную волновую форму, если она уже построена.
pub fn get_cached_waveform(path: &Path) -> Option<Arc<Vec<WaveformPoint>>> {
    let guard = get_cache().lock().unwrap();
    guard.get(path).cloned()
}

/// Запустить расчёт волновой формы в фоне (с проверкой кэша).
pub fn request_waveform<F>(path: PathBuf, num_bins: usize, callback: F)
where
    F: FnOnce(Arc<Vec<WaveformPoint>>) + Send + 'static,
{
    if let Some(cached) = get_cached_waveform(&path) {
        callback(cached);
        return;
    }

    std::thread::Builder::new()
        .name("audio-waveform".into())
        .spawn(move || {
            let points = compute_waveform_peaks(&path, num_bins).unwrap_or_else(|err| {
                tracing::warn!(target: "audio", path = %path.display(), error = %err, "ошибка расчёта волновой формы");
                vec![WaveformPoint::default(); num_bins]
            });
            let arc = Arc::new(points);
            {
                let mut guard = get_cache().lock().unwrap();
                guard.insert(path, Arc::clone(&arc));
            }
            callback(arc);
        })
        .ok();
}

/// Расчёт карты пиков из сэмплов PCM в памяти (для тестов и экспорта).
#[allow(dead_code)]
pub fn compute_peaks_from_samples(
    samples: &[f32],
    channels: usize,
    num_bins: usize,
) -> Vec<WaveformPoint> {
    if num_bins == 0 {
        return Vec::new();
    }
    let ch = channels.max(1);
    let frames = samples.len() / ch;
    if frames == 0 {
        return vec![WaveformPoint::default(); num_bins];
    }

    let mut result = Vec::with_capacity(num_bins);
    for b in 0..num_bins {
        let start_f = b * frames / num_bins;
        let end_f = ((b + 1) * frames / num_bins).max(start_f + 1).min(frames);
        let mut min_val = 0.0_f32;
        let mut max_val = 0.0_f32;

        for f in start_f..end_f {
            let idx = f * ch;
            for c in 0..ch {
                if idx + c < samples.len() {
                    let s = samples[idx + c];
                    if s < min_val {
                        min_val = s;
                    }
                    if s > max_val {
                        max_val = s;
                    }
                }
            }
        }
        result.push(WaveformPoint {
            min: min_val.clamp(-1.0, 0.0),
            max: max_val.clamp(0.0, 1.0),
        });
    }
    result
}

/// Построение карты пиков аудиофайла через symphonia (чистый Rust, без FFmpeg).
pub fn compute_waveform_peaks(path: &Path, num_bins: usize) -> anyhow::Result<Vec<WaveformPoint>> {
    let file = File::open(path)?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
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
        .ok_or_else(|| anyhow::anyhow!("нет аудиодорожки в контейнере"))?
        .clone();

    let track_id = track.id;
    let codec_params = match track.codec_params {
        Some(CodecParameters::Audio(p)) => p,
        _ => return Err(anyhow::anyhow!("не аудиодорожка")),
    };

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())?;

    // Читаем пакетами и собираем локальные блоки min/max (например по ~1024 сэмплов)
    let mut block_peaks: Vec<(f32, f32)> = Vec::new();
    let mut pcm_buf = Vec::new();

    while let Ok(Some(packet)) = reader.next_packet() {
        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(symphonia::core::errors::Error::ResetRequired) => break,
            Err(err) => return Err(err.into()),
        };

        pcm_buf.clear();
        decoded.copy_to_vec_interleaved::<f32>(&mut pcm_buf);
        if pcm_buf.is_empty() {
            continue;
        }

        for chunk in pcm_buf.chunks(1024) {
            let mut min_val = 0.0_f32;
            let mut max_val = 0.0_f32;
            for &s in chunk {
                if s < min_val {
                    min_val = s;
                }
                if s > max_val {
                    max_val = s;
                }
            }
            block_peaks.push((min_val, max_val));
        }
    }

    if block_peaks.is_empty() {
        return Ok(vec![WaveformPoint::default(); num_bins]);
    }

    // Ресемплируем block_peaks в целевые num_bins
    let mut result = Vec::with_capacity(num_bins);
    let total_blocks = block_peaks.len();
    for b in 0..num_bins {
        let start_i = b * total_blocks / num_bins;
        let end_i = ((b + 1) * total_blocks / num_bins)
            .max(start_i + 1)
            .min(total_blocks);
        let mut min_val = 0.0_f32;
        let mut max_val = 0.0_f32;
        for &(bl_min, bl_max) in &block_peaks[start_i..end_i] {
            if bl_min < min_val {
                min_val = bl_min;
            }
            if bl_max > max_val {
                max_val = bl_max;
            }
        }
        result.push(WaveformPoint {
            min: min_val.clamp(-1.0, 0.0),
            max: max_val.clamp(0.0, 1.0),
        });
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_peaks_from_silence() {
        let samples = vec![0.0_f32; 1000];
        let peaks = compute_peaks_from_samples(&samples, 2, 10);
        assert_eq!(peaks.len(), 10);
        for p in peaks {
            assert_eq!(p.min, 0.0);
            assert_eq!(p.max, 0.0);
        }
    }

    #[test]
    fn test_peaks_from_sine() {
        let mut samples = Vec::new();
        for i in 0..2000 {
            // Быстрый синус (период ~12 сэмплов), чтобы каждый бин захватывал и пик, и впадину
            let s = (i as f32 * 0.5).sin();
            samples.push(s);
            samples.push(s);
        }
        let peaks = compute_peaks_from_samples(&samples, 2, 20);
        assert_eq!(peaks.len(), 20);
        for p in peaks {
            assert!(p.min < -0.8);
            assert!(p.max > 0.8);
        }
    }
}
