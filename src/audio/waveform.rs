//! Расчёт и кэширование волновой формы (Waveform) аудиотрека.
//!
//! Инвариант: выполняется строго в фоне (`audio-waveform` поток), не блокируя
//! холодный старт и без инициализации FFmpeg для форматов, поддерживаемых `symphonia`.

use crate::files::FileVersion;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

const MAX_BINS: usize = 4096;
const CACHE_ENTRIES: usize = 64;
type Peaks = Arc<Vec<WaveformPoint>>;
type Callback = Box<dyn FnOnce(Peaks, u64) + Send>;

struct Request {
    path: PathBuf,
    bins: usize,
    generation: u64,
    callback: Callback,
}

struct Queue {
    pending: Option<Request>,
    running: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    pending: None,
    running: false,
});
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn is_current(generation: u64) -> bool {
    GENERATION.load(Ordering::Acquire) == generation
}

pub fn cancel_waveform() {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    GENERATION.fetch_add(1, Ordering::AcqRel);
    queue.pending = None;
}

/// Only the current track needs analysis. One worker consumes the newest request.
/// Check the generation again when applying an already queued UI event.
pub fn request_waveform<F>(path: PathBuf, num_bins: usize, callback: F)
where
    F: FnOnce(Peaks, u64) + Send + 'static,
{
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    queue.pending = Some(Request {
        path,
        bins: num_bins,
        generation,
        callback: Box::new(callback),
    });
    if !queue.running {
        match std::thread::Builder::new()
            .name("audio-waveform".into())
            .spawn(worker)
        {
            Ok(_) => queue.running = true,
            Err(error) => {
                queue.pending = None;
                tracing::warn!(target: "audio", %error, "не удалось запустить расчёт волновой формы");
            }
        }
    }
}

fn worker() {
    loop {
        let request = {
            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(request) = queue.pending.take() else {
                queue.running = false;
                return;
            };
            request
        };
        let Request {
            path,
            bins,
            generation,
            callback,
        } = request;
        let result = waveform(&path, bins, || is_current(generation));
        if is_current(generation) {
            match result {
                Ok(points) => callback(points, generation),
                Err(error) => {
                    tracing::warn!(target: "audio", path = %path.display(), %error, "ошибка расчёта волновой формы")
                }
            }
        }
    }
}

#[derive(PartialEq)]
struct CacheKey {
    path: PathBuf,
    version: FileVersion,
    bins: usize,
}

static CACHE: Mutex<VecDeque<(CacheKey, Peaks)>> = Mutex::new(VecDeque::new());

fn waveform(path: &Path, bins: usize, current: impl Fn() -> bool) -> anyhow::Result<Peaks> {
    anyhow::ensure!(
        (1..=MAX_BINS).contains(&bins),
        "invalid waveform resolution"
    );
    let path = path.canonicalize()?;
    let version = FileVersion::read(&path)?;
    let key = CacheKey {
        path,
        version,
        bins,
    };
    anyhow::ensure!(current(), "cancelled");
    if let Some((_, points)) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| k == &key)
    {
        return Ok(points.clone());
    }
    let points = Arc::new(compute_waveform_peaks(&key.path, bins, &current)?);
    version.verify(&key.path)?;
    anyhow::ensure!(current(), "cancelled");
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= CACHE_ENTRIES {
        cache.pop_front();
    }
    cache.push_back((key, points.clone()));
    Ok(points)
}

impl WaveformPoint {
    fn merge(&mut self, point: Self) {
        self.min = self.min.min(point.min);
        self.max = self.max.max(point.max);
    }
}

// Unknown duration and variable packet sizes are common. Compact adjacent
// equal-length frame blocks in pairs, keeping at least 16 blocks per output
// bin on long tracks. The last, partial block counts only its actual frames.
struct Envelope {
    blocks: Vec<WaveformPoint>,
    frames: u64,
    stride: u64,
    bins: usize,
}

impl Envelope {
    fn new(bins: usize) -> Self {
        Self {
            blocks: Vec::with_capacity(32 * bins),
            frames: 0,
            stride: 1,
            bins,
        }
    }

    fn extend(&mut self, samples: &[f32], channels: usize) {
        for frame in samples.chunks_exact(channels) {
            if self.frames.is_multiple_of(self.stride) {
                if self.blocks.len() == 32 * self.bins {
                    for i in 0..self.blocks.len() / 2 {
                        let mut pair = self.blocks[2 * i];
                        pair.merge(self.blocks[2 * i + 1]);
                        self.blocks[i] = pair;
                    }
                    self.blocks.truncate(self.blocks.len() / 2);
                    self.stride *= 2;
                }
                self.blocks.push(WaveformPoint::default());
            }
            if let Some(point) = self.blocks.last_mut() {
                for &s in frame {
                    if s.is_finite() {
                        point.min = point.min.min(s).max(-1.);
                        point.max = point.max.max(s).min(1.);
                    }
                }
            }
            self.frames += 1;
        }
    }

    fn finish(self) -> Vec<WaveformPoint> {
        let mut points = vec![WaveformPoint::default(); self.bins];
        if self.frames == 0 {
            return points;
        }
        let boundary = |b: usize| (b as u128 * self.frames as u128 / self.bins as u128) as u64;
        for (i, point) in points.iter_mut().enumerate() {
            let start = boundary(i);
            let end = boundary(i + 1).max(start + 1);
            for &block in
                &self.blocks[(start / self.stride) as usize..end.div_ceil(self.stride) as usize]
            {
                point.merge(block);
            }
        }
        points
    }
}

#[cfg(test)]
fn compute_peaks_from_samples(
    samples: &[f32],
    channels: usize,
    num_bins: usize,
) -> Vec<WaveformPoint> {
    let mut envelope = Envelope::new(num_bins);
    envelope.extend(samples, channels);
    envelope.finish()
}

fn compute_waveform_peaks(
    path: &Path,
    num_bins: usize,
    current: &impl Fn() -> bool,
) -> anyhow::Result<Vec<WaveformPoint>> {
    let mut source = super::pcm::Source::open(path)?;
    let mut envelope = Envelope::new(num_bins);
    let mut pcm = Vec::new();
    loop {
        anyhow::ensure!(current(), "cancelled");
        if !source.read(&mut pcm)? {
            break;
        }
        if !pcm.is_empty() {
            envelope.extend(&pcm, usize::from(source.format().1));
        }
    }
    anyhow::ensure!(envelope.frames > 0, "empty audio stream");
    Ok(envelope.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, feature = "windows-system-codecs"))]
    #[test]
    #[ignore = "KOMA_TEST_AUDIO_DIR from wave03_fixtures.py"]
    fn system_aac_editor_and_waveform() {
        use crate::audio::export::decode_audio_slice;
        use std::sync::atomic::AtomicBool;

        let file = PathBuf::from(std::env::var_os("KOMA_TEST_AUDIO_DIR").unwrap()).join("03.m4a");
        let peaks = waveform(&file, 16, || true).unwrap();
        assert!(peaks[0].max < 0.15 && peaks[2].max > 0.3);
        let slice = |start, end, cancel| {
            decode_audio_slice(&file, start, end, &AtomicBool::new(cancel), |_| {})
        };
        let (pcm, rate, channels) = slice(0., 0.2, false).unwrap();
        assert_eq!((rate, channels, pcm.len()), (48000, 2, 19200));
        let (trim, _, _) = slice(0.1, 0.2, false).unwrap();
        assert_eq!(trim, pcm[9600..]);
        assert!(slice(0., 0.1, true).is_err());
        assert!(slice(0., 1000., false).is_err());
    }

    #[test]
    #[ignore = "KOMA_TEST_PCM_LEGACY and KOMA_TEST_AUDIO_VARIANTS synthetic 48 kHz stereo tones"]
    fn offline_pcm_formats() {
        for (root, names) in [
            (
                "KOMA_TEST_PCM_LEGACY",
                &[
                    "source.ac3",
                    "source.eac3",
                    "source.mp2",
                    "source.wma",
                    "source.aiff",
                    "source.caf",
                    "source.alac",
                    "source.m4a",
                ][..],
            ),
            (
                "KOMA_TEST_AUDIO_VARIANTS",
                &[
                    "alac.m4b",
                    "aac.m4b",
                    "le.aifc",
                    "ima.aifc",
                    "alac.caf",
                    "pcm24.aif",
                    "flac.mka",
                    "opus.weba",
                    "wave.wave",
                ][..],
            ),
        ] {
            let dir = PathBuf::from(std::env::var_os(root).unwrap());
            for name in names {
                eprintln!("offline PCM: {name}");
                check_offline_pcm(&dir.join(name));
            }
        }
    }

    fn check_offline_pcm(file: &Path) {
        use crate::audio::{
            dsp::DspSharedParams,
            edit::{
                AudioEditState, apply_edits_to_pcm, compute_normalization_gain, find_peak_amplitude,
            },
            export::{
                AudioExportFormat, AudioExportOptions, decode_audio_slice, export_audio_async,
                selection_gain,
            },
        };
        use std::{
            sync::{atomic::AtomicBool, mpsc},
            time::Duration,
        };

        let original = std::fs::read(file).unwrap();
        let peaks = waveform(file, 31, || true).unwrap();
        let cancel = AtomicBool::new(false);
        let (pcm, rate, channels) = decode_audio_slice(file, 0., 1., &cancel, |_| {}).unwrap();
        assert_eq!((rate, channels), (48_000, 2));
        assert!((27_000..34_000).contains(&(pcm.len() / 2)));
        assert!(pcm.iter().all(|s| s.is_finite()));
        assert!(find_peak_amplitude(&pcm) > 0.03);
        assert_eq!(*peaks, compute_peaks_from_samples(&pcm, 2, 31));
        let edit = AudioEditState {
            trim_start_sec: 0.1,
            trim_end_sec: 0.4,
            fade_in_sec: 0.03,
            fade_out_sec: 0.025,
            gain_db: 4.0,
            include_eq_and_speed: false,
        };
        let expected = &pcm[9600..38_400];
        let mut normalized = expected.to_vec();
        apply_edits_to_pcm(
            &mut normalized,
            rate,
            channels,
            &AudioEditState {
                gain_db: 0.,
                ..edit.clone()
            },
        );
        let measured = selection_gain(file, edit.clone(), &cancel).unwrap();
        assert!(
            (measured - compute_normalization_gain(find_peak_amplitude(&normalized))).abs() < 0.001
        );
        let mut adjusted = expected.to_vec();
        apply_edits_to_pcm(&mut adjusted, rate, channels, &edit);
        let dir = crate::files::test_dir();
        let target = dir.join("selection.wav");
        for abort in [true, false] {
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            export_audio_async(
                file.to_path_buf(),
                target.clone(),
                AudioExportOptions {
                    source_version: Some(FileVersion::read(file).unwrap()),
                    format: AudioExportFormat::Wav32Float,
                    edit: edit.clone(),
                    ..Default::default()
                },
                DspSharedParams::new(),
                cancel.clone(),
                move |_| cancel.store(abort, Ordering::Relaxed),
                move |result| tx.send(result).unwrap(),
            )
            .unwrap();
            let result = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if abort {
                assert!(result.is_err());
                assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            } else {
                result.unwrap();
            }
        }
        let bytes = std::fs::read(&target).unwrap();
        assert_eq!(&bytes[20..24], &[3, 0, 2, 0]);
        assert_eq!(&bytes[24..28], &rate.to_le_bytes());
        assert_eq!(bytes.len(), 44 + 4 * adjusted.len());
        for (i, (chunk, expected)) in bytes[44..]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(adjusted)
            .enumerate()
        {
            let actual = f32::from_le_bytes(*chunk);
            assert!(
                (actual - expected).abs() < 1e-5,
                "sample {i}: {actual} vs {expected}"
            );
        }
        assert_eq!(std::fs::read(file).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "KOMA_TEST_PCM_LAYOUTS with mono.ac3 (44.1 kHz), surround.eac3 (5.1) and two.mka (two AC-3 tracks)"]
    fn offline_pcm_layouts() {
        use crate::audio::export::decode_audio_slice;
        use std::sync::atomic::AtomicBool;

        let dir = PathBuf::from(std::env::var_os("KOMA_TEST_PCM_LAYOUTS").unwrap());
        let slice =
            |name| decode_audio_slice(&dir.join(name), 0.1, 0.2, &AtomicBool::new(false), |_| {});
        let (pcm, rate, channels) = slice("mono.ac3").unwrap();
        assert_eq!((rate, channels, pcm.len()), (44_100, 1, 4410));
        assert!(pcm.iter().any(|s| *s > 0.1));
        assert!(
            waveform(&dir.join("surround.eac3"), 31, || true)
                .unwrap()
                .iter()
                .any(|p| p.max > 0.03)
        );
        assert!(
            slice("surround.eac3")
                .unwrap_err()
                .to_string()
                .contains("моно")
        );
        assert!(slice("two.mka").unwrap_err().to_string().contains("одна"));
    }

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
    #[test]
    fn bounded_envelope_keeps_tail_and_ignores_packet_boundaries() {
        let mut samples = vec![0.0; 200_002];
        samples[100_001] = -1.;
        samples[200_000] = 2.;
        samples[200_001] = f32::NAN;
        let mut envelope = Envelope::new(5);
        for packet in samples.chunks(222) {
            envelope.extend(packet, 2);
            assert!(envelope.blocks.len() <= 160);
        }
        let peaks = envelope.finish();
        assert_eq!(peaks, compute_peaks_from_samples(&samples, 2, 5));
        assert_eq!(peaks[2].min, -1.);
        assert_eq!(peaks[4].max, 1.);
        assert_eq!(peaks[3], WaveformPoint::default());
    }

    #[test]
    fn cached_waveform_checks_resolution_and_cancellation() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.flac");
        let peaks = waveform(&file, 8, || true).unwrap();
        assert!(Arc::ptr_eq(&peaks, &waveform(&file, 8, || true).unwrap()));
        assert_eq!(waveform(&file, 9, || true).unwrap().len(), 9);
        assert!(waveform(&file, 8, || false).is_err());
        assert!(waveform(&file, usize::MAX, || true).is_err());
    }

    #[test]
    fn replaced_source_does_not_reuse_peaks() {
        let dir = std::env::temp_dir().join(format!("koma-waveform-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("track.flac");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.flac"),
            &file,
        )
        .unwrap();
        assert!(waveform(&file, 32, || true).is_ok());
        std::fs::write(&file, b"broken").unwrap();
        assert!(waveform(&file, 32, || true).is_err());
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
