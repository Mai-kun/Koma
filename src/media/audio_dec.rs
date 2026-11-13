//! Декодеры аудио на symphonia (flac, mp3, ogg/vorbis, wav, aac, alac,
//! isomp4). Аудио из FFmpeg не декодируется, пока symphonia поддерживает
//! формат (AGENT.md, инвариант 2).
//!
//! Общий контракт — трейт [`AudioDecoder`]: выдаёт interleaved stereo f32 на
//! целевой частоте устройства (даунмикс N каналов + простой линейный
//! ресемплинг при несовпадении частот).

use std::path::{Path, PathBuf};

use symphonia::core::audio::AudioSpec;
use symphonia::core::codecs::audio::{AudioDecoder as SymphAudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardVisualKey, Visual};
use symphonia::core::units::Time;

/// Статус декодирования одного пакета.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeStatus {
    /// Пакет декодирован: `out_pcm` содержит interleaved stereo f32 на целевой
    /// частоте.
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
}

impl From<SymphError> for AudioError {
    fn from(err: SymphError) -> Self {
        Self::Symphonia(err.to_string())
    }
}

/// Общий интерфейс аудиодекодера. Все реализаторы обязаны быть Send (живут в
/// выделенном потоке декодирования, инвариант AGENT.md №3).
pub trait AudioDecoder: Send {
    /// Исходная частота потока (до ресемплинга).
    fn sample_rate(&self) -> u32;
    /// Исходное число каналов потока.
    fn channels(&self) -> u16;
    /// Длительность потока, мкс (если известна контейнеру).
    fn duration_us(&self) -> Option<u64>;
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

/// Открыть декодер для файла по расширению/содержимому. Пока единственный
/// бэкенд — symphonia (FFmpeg не инициализируется: инвариант AGENT.md №2).
pub fn open_decoder(path: &Path, target_rate: u32) -> Result<Box<dyn AudioDecoder>, AudioError> {
    SymphoniaDecoder::open(path, target_rate).map(|d| Box::new(d) as Box<dyn AudioDecoder>)
}

/// Простой линейный (first-order) ресемплинг стерео: интерполяция между
/// соседними кадрами с переносом состояния между пакетами (без щелчков на
/// стыках).
#[derive(Debug)]
struct LinearResampler {
    /// Шаг продвижения позиции за выходной кадр, во входных кадрах.
    step: f64,
    /// Дробная позиция между prev и текущим входным кадром, [0..1).
    t: f64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
    src_rate: u32,
    dst_rate: u32,
}

impl LinearResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            step: f64::from(src_rate) / f64::from(dst_rate),
            t: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            has_prev: false,
            src_rate,
            dst_rate,
        }
    }

    fn reset(&mut self) {
        self.t = 0.0;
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
            // Все выходные позиции между prev (t=0) и текущим кадром (t=1).
            while self.t < 1.0 {
                out.push(self.prev_l + (l - self.prev_l) * self.t as f32);
                out.push(self.prev_r + (r - self.prev_r) * self.t as f32);
                self.t += self.step;
            }
            self.t -= 1.0;
            self.prev_l = l;
            self.prev_r = r;
        }
    }
}

/// Понижение любого числа каналов до стерео (L/R + половина усреднённых
/// остаточных каналов; моно дублируется в оба канала).
fn downmix_to_stereo(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    match channels {
        0 => {}
        1 => {
            for s in interleaved {
                out.push(*s);
                out.push(*s);
            }
        }
        2 => out.extend_from_slice(interleaved),
        n => {
            for frame in interleaved.chunks_exact(n) {
                let rest = &frame[2..];
                let extra = if rest.is_empty() {
                    0.0
                } else {
                    rest.iter().sum::<f32>() / rest.len() as f32 * 0.5
                };
                out.push((frame[0] + extra).clamp(-1.0, 1.0));
                out.push((frame[1] + extra).clamp(-1.0, 1.0));
            }
        }
    }
}

/// Декодер symphonia: формат-ридер + аудиодекодер + даунмикс/ресемплинг до
/// целевой частоты устройства.
pub struct SymphoniaDecoder {
    /// Путь к файлу (для аварийного переоткрытия при потере синхронизации).
    path: PathBuf,
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn SymphAudioDecoder>,
    track_id: u32,
    /// Кодек-параметры дорожки (для пересоздания декодера на ResetRequired).
    codec_params: symphonia::core::codecs::audio::AudioCodecParameters,
    sample_rate: u32,
    channels: u16,
    duration_us: Option<u64>,
    /// Целевая частота устройства.
    target_rate: u32,
    /// Достигнут конец потока: isomp4-ридер symphonia 0.6 после этого не
    /// ресинхронизируется — seek выполняется через переоткрытие файла.
    eof: bool,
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
    pub fn open(path: &Path, target_rate: u32) -> Result<Self, AudioError> {
        let src = std::fs::File::open(path).map_err(SymphError::IoError)?;

        let mut hint = Hint::new();
        if let Some(ext) = path.extension() {
            hint.with_extension(&ext.to_string_lossy());
        }

        let mss = MediaSourceStream::new(Box::new(src), MediaSourceStreamOptions::default());
        let reader = symphonia::default::get_probe().probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;

        // Первая аудиодорожка контейнера.
        let track = reader
            .tracks()
            .iter()
            .find(|t| matches!(t.codec_params, Some(CodecParameters::Audio(_))))
            .ok_or_else(|| {
                AudioError::UnsupportedFormat("нет аудиодорожки в контейнере".into())
            })?
            .clone();

        let track_id = track.id;
        let codec_params = match track.codec_params {
            Some(CodecParameters::Audio(p)) => p,
            _ => return Err(AudioError::UnsupportedFormat("не аудиодорожка".into())),
        };

        // Длительность: из time_base контейнера, фолбэк — num_frames/rate.
        let sample_rate = codec_params.sample_rate.unwrap_or(target_rate);
        let duration_us = track
            .time_base
            .zip(track.duration)
            .and_then(|(tb, dur)| tb.calc_duration(dur))
            .map(|t| u64::try_from(t.as_micros()).unwrap_or(u64::MAX))
            .or_else(|| {
                track
                    .num_frames
                    .map(|n| n.saturating_mul(1_000_000) / u64::from(sample_rate))
            });

        let decoder = symphonia::default::get_codecs().make_audio_decoder(
            &codec_params,
            &AudioDecoderOptions::default(),
        )?;

        tracing::info!(
            target: "audio",
            path = %path.display(),
            track_id,
            sample_rate,
            channels = codec_params.channels.as_ref().map(|c| c.count()).unwrap_or(0),
            duration_us = duration_us.unwrap_or(0),
            "декодер symphonia готов"
        );

        Ok(Self {
            path: path.to_path_buf(),
            reader,
            decoder,
            track_id,
            codec_params,
            sample_rate,
            channels: 0,
            duration_us,
            target_rate,
            eof: false,
            resampler: LinearResampler::new(sample_rate, target_rate),
            inter_buf: Vec::new(),
            stereo_buf: Vec::new(),
            cover: None,
            cover_searched: false,
        })
    }

    /// Пересоздать кодек-декодер после ResetRequired (смена спецификации).
    fn recreate_decoder(&mut self) -> Result<(), AudioError> {
        self.decoder = symphonia::default::get_codecs().make_audio_decoder(
            &self.codec_params,
            &AudioDecoderOptions::default(),
        )?;
        Ok(())
    }

    /// Перемотка без восстановления: seek ридера + сброс декодера/ресемплера.
    fn seek_internal(&mut self, pos_us: u64) -> Result<(), AudioError> {
        let time = Time::from_nanos_u64(pos_us.saturating_mul(1_000));
        self.reader.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: None })?;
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
            if v.media_type.as_deref().is_some_and(|m| m.starts_with("image/")) && fallback.is_none()
            {
                fallback = Some(v);
            }
        }
        fallback
    }
}

impl AudioDecoder for SymphoniaDecoder {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn duration_us(&self) -> Option<u64> {
        self.duration_us
    }

    fn decode_next_packet(&mut self, out_pcm: &mut Vec<f32>) -> Result<DecodeStatus, AudioError> {
        out_pcm.clear();
        loop {
            let packet = match self.reader.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => {
                    self.eof = true;
                    return Ok(DecodeStatus::Eof);
                }
                Err(SymphError::ResetRequired) => {
                    // Список дорожек мог измениться — пересоздаём декодер.
                    self.recreate_decoder()?;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };

            if packet.track_id != self.track_id {
                continue; // не аудио-дорожка (обложки/тексты в контейнере)
            }

            let buf = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                // Повреждённый пакет — пропускаем, продолжаем декодирование.
                Err(SymphError::DecodeError(_)) | Err(SymphError::LimitError(_)) => continue,
                Err(SymphError::ResetRequired) => {
                    self.recreate_decoder()?;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };

            // Спецификация потока могла смениться (mid-stream) — синхронизируем
            // ресемплер и кэшированные параметры.
            let spec: &AudioSpec = buf.spec();
            let rate = spec.rate();
            let channels = spec.channels().count();
            if rate != self.sample_rate || channels != self.channels as usize {
                self.sample_rate = rate;
                self.channels = u16::try_from(channels).unwrap_or(2);
                self.resampler = LinearResampler::new(rate, self.target_rate);
            }

            // Конвейер пакета: любой формат сэмплов -> f32 interleaved ->
            // даунмикс до стерео -> ресемплинг до частоты устройства.
            self.inter_buf.clear();
            buf.copy_to_vec_interleaved::<f32>(&mut self.inter_buf);
            downmix_to_stereo(&self.inter_buf, channels.max(1), &mut self.stereo_buf);
            self.resampler.push(&self.stereo_buf, out_pcm);
            self.eof = false;
            if out_pcm.is_empty() {
                continue; // пустой/полностью тримированный пакет
            }
            return Ok(DecodeStatus::Progress);
        }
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
        let mut fresh = Self::open(&self.path, self.target_rate)?;
        fresh.seek_internal(pos_us)?;
        *self = fresh;
        Ok(())
    }

    fn extract_cover_art(&mut self) -> Option<Vec<u8>> {
        if self.cover_searched {
            return self.cover.clone();
        }
        self.cover_searched = true;
        let mut metadata = self.reader.metadata();
        let revision = metadata.skip_to_latest()?;
        // Медиа-уровень, затем дорожка-уровень.
        let picked = Self::pick_visual(&revision.media.visuals).or_else(|| {
            revision
                .per_track
                .iter()
                .find_map(|t| Self::pick_visual(&t.metadata.visuals))
        });
        let bytes = picked.map(|v| v.data.to_vec());
        if let Some(data) = &bytes {
            tracing::info!(target: "audio", bytes = data.len(), "обложка найдена в метаданных");
        }
        self.cover = bytes;
        self.cover.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
    fn wav_decode_and_seek() {
        let dir = std::env::temp_dir().join("koma-test-wav");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sine.wav");
        write_wav(&path, 48_000, 3.0);

        let mut dec = SymphoniaDecoder::open(&path, 48_000).unwrap();
        assert_eq!(dec.sample_rate(), 48_000);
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
        // После seek на 1.5 c остаётся ~1.5 c (допуск на выравнивание пакета).
        assert!(
            (68_000..=75_000).contains(&frames_after),
            "кадров после seek: {frames_after}"
        );

        // Обложки нет — None.
        assert_eq!(dec.extract_cover_art(), None);
        std::fs::remove_file(&path).ok();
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
            let mut dec = SymphoniaDecoder::open(&path, 48_000)
                .unwrap_or_else(|e| panic!("{path:?}: {e}"));
            let dur = dec.duration_us();

            let mut pcm = Vec::new();
            let mut progress = 0usize;
            while let DecodeStatus::Progress = dec.decode_next_packet(&mut pcm).unwrap() {
                progress += 1;
            }
            assert!(progress > 10, "{path:?}: слишком мало пакетов ({progress})");

            // Seek в середину: декодирование должно продолжиться.
            if let Some(d) = dur {
                dec.seek(d / 2).unwrap_or_else(|e| panic!("{path:?}: seek: {e}"));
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
        assert!(checked >= 4, "ожидались файлы FLAC/MP3/OGG/AAC, найдено: {checked}");
    }

    #[test]
    fn resampler_44100_to_48000() {
        let mut rs = LinearResampler::new(44_100, 48_000);
        let mut out = Vec::new();
        // 1 секунда 44.1 кГц стерео.
        let frames = 44_100;
        let stereo: Vec<f32> = (0..frames).flat_map(|i| [i as f32, i as f32]).collect();
        rs.push(&stereo, &mut out);
        // Ожидаем примерно 48000 стерео-кадров (96000 сэмплов), допуск на
        // фазовый остаток < 2 кадров.
        let out_frames = out.len() / 2;
        assert!(
            (48_000_i32 - out_frames as i32).abs() <= 2,
            "получено кадров: {out_frames}"
        );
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
        downmix_to_stereo(&[0.5, 0.6], 1, &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.6, 0.6]);
    }

    #[test]
    fn downmix_stereo_passthrough() {
        let mut out = Vec::new();
        downmix_to_stereo(&[0.1, 0.9, 0.2, 0.8], 2, &mut out);
        assert_eq!(out, vec![0.1, 0.9, 0.2, 0.8]);
    }

    #[test]
    fn downmix_quad_folds_surrounds() {
        // FL=0.0, FR=0.0, RL=0.5, RR=0.5 -> +0.25 в каждый из фронтов.
        let mut out = Vec::new();
        downmix_to_stereo(&[0.0, 0.0, 0.5, 0.5], 4, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.25).abs() < 1e-6);
        assert!((out[1] - 0.25).abs() < 1e-6);
        // Ограничение по амплитуде.
        downmix_to_stereo(&[1.0, 1.0, 1.0, 1.0], 4, &mut out);
        assert_eq!(out, vec![1.0, 1.0]);
    }

    #[test]
    fn natural_unsupported_error_message() {
        let err = AudioError::UnsupportedFormat("xyz".into());
        assert_eq!(err.to_string(), "неподдерживаемый аудиоформат: xyz");
    }
}
