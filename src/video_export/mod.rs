//! Offline video jobs. No player, Slint, GL or decoder references cross this boundary.
mod audio;
mod caps;
mod color;
mod copy;
mod encoder;
mod geometry;
mod grade;
mod job;
mod subtitle;
pub(crate) mod thumbnail;
mod transcode;

pub use caps::Caps;
pub use encoder::{Encoder, Encoding};
pub use job::{Completion, Job};
mod probe;
mod process;
mod publication;

use crate::paths::background_command as command;
use crate::{files::FileVersion, video_tools::VideoEdits};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Input {
    pub path: PathBuf,
    pub(crate) version: FileVersion,
}

impl Input {
    pub fn read(path: PathBuf) -> Result<Self> {
        publication::local(&path)?;
        Ok(Self {
            version: FileVersion::read(&path)?,
            path,
        })
    }
    fn verify(&self) -> Result<()> {
        publication::local(&self.path)?;
        self.version.verify(&self.path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Mkv,
    Webm,
}
impl Container {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Webm => "webm",
        }
    }
    fn muxer(self) -> &'static str {
        if self == Self::Mkv {
            "matroska"
        } else {
            self.extension()
        }
    }
}
// An omitted track has no row in the Request; every row has a source.
#[derive(Clone, Debug)]
pub enum Audio {
    Embedded(usize),
    External(Input),
}
#[derive(Clone, Debug)]
pub enum Sub {
    Embedded(usize),
    External(Input),
}

pub const MAX_EXPORT_TRACKS: usize = 8;

#[derive(Clone, Debug)]
pub struct AudioTrack {
    pub source: Audio,
    pub offset_ms: i32,
    pub kbps: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitleMode {
    Soft,
    Burn,
}

#[derive(Clone, Debug)]
pub struct SubtitleTrack {
    pub source: Sub,
    pub offset_ms: i32,
    pub mode: SubtitleMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    Sdr,
    PreserveHdr10,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub id: u64,
    pub source: Input,
    pub video: usize,
    /// Signed container timestamp of video time zero, in microseconds.
    pub origin: i64,
    pub duration: i64,
    pub start: i64,
    pub end: i64,
    pub edits: VideoEdits,
    pub container: Container,
    pub encoding: Option<Encoding>,
    pub rate: f64,
    pub audio: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
    pub color_mode: ColorMode,
    pub chapters: bool,
    pub destination: PathBuf,
}
impl Request {
    pub fn whole(&self) -> bool {
        self.start == 0 && self.end == self.duration
    }
    pub fn output_us(&self) -> i64 {
        ((self.end - self.start) as f64 / self.rate).round() as i64
    }
    pub fn has_burn(&self) -> bool {
        self.subtitles
            .iter()
            .any(|row| row.mode == SubtitleMode::Burn)
    }
    pub fn soft_count(&self) -> usize {
        self.subtitles
            .iter()
            .filter(|row| row.mode == SubtitleMode::Soft)
            .count()
    }
    fn validate_tracks(&self) -> Result<()> {
        ensure!(
            self.audio.len() <= MAX_EXPORT_TRACKS && self.subtitles.len() <= MAX_EXPORT_TRACKS,
            "Не более восьми дорожек каждого типа"
        );
        ensure!(
            self.subtitles
                .iter()
                .filter(|row| row.mode == SubtitleMode::Burn)
                .count()
                <= 1,
            "Можно наложить на видео только одну дорожку субтитров"
        );
        let mut embedded = std::collections::HashSet::new();
        // Captured FileVersion includes filesystem identity, size and mtime.
        // Equal versions catch aliases/hardlinks of the same captured file;
        // path equality also rejects duplicates with a changed version.
        let mut external = vec![(self.source.path.clone(), self.source.version)];
        let mut add_external = |input: &Input| -> Result<()> {
            publication::local(&input.path)?;
            ensure!(
                !external
                    .iter()
                    .any(|(path, version)| path == &input.path || *version == input.version),
                "Повторяющийся внешний файл"
            );
            external.push((input.path.clone(), input.version));
            Ok(())
        };
        for row in &self.audio {
            ensure!(
                row.offset_ms.unsigned_abs() <= 60_000 && (64..=256).contains(&row.kbps),
                "Недопустимый сдвиг или битрейт аудиодорожки"
            );
            match &row.source {
                Audio::Embedded(index) => ensure!(
                    *index != self.video && embedded.insert(*index),
                    "Повторяющийся индекс дорожки"
                ),
                Audio::External(input) => add_external(input)?,
            }
        }
        for row in &self.subtitles {
            ensure!(
                row.offset_ms.unsigned_abs() <= 60_000,
                "Недопустимый сдвиг субтитров"
            );
            match &row.source {
                Sub::Embedded(index) => ensure!(
                    *index != self.video && embedded.insert(*index),
                    "Повторяющийся индекс дорожки"
                ),
                Sub::External(input) => add_external(input)?,
            }
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.start >= 0
                && self.end > self.start
                && self.end <= self.duration
                && self.duration <= i64::MAX / 4
                && self.origin.checked_add(self.end).is_some(),
            "Укажите интервал в пределах видео. Начало должно быть раньше конца."
        );
        ensure!(
            [0.5, 1.0, 1.5, 2.0].contains(&self.rate),
            "Недопустимая скорость"
        );
        self.validate_tracks()?;
        ensure!(
            self.destination
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case(self.container.extension())),
            "Укажите новый файл с расширением .{}",
            self.container.extension()
        );
        Ok(())
    }
}

#[derive(Default)]
pub struct Control {
    cancel: AtomicBool,
    progress: AtomicU64,
}
impl Control {
    fn check(&self) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Acquire), "Экспорт отменён");
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}
impl Tools {
    fn locate() -> Result<Self> {
        let dir = crate::export_tools::locate(true)?;
        Ok(Self::from_dir(&dir))
    }
    pub(crate) fn from_dir(dir: &Path) -> Self {
        Self {
            ffmpeg: crate::export_tools::binary(dir, "ffmpeg"),
            ffprobe: crate::export_tools::binary(dir, "ffprobe"),
        }
    }
    fn ffmpeg(&self) -> Command {
        let mut cmd = command(&self.ffmpeg);
        cmd.args(["-nostdin", "-hide_banner", "-v", "error", "-xerror"]);
        cmd
    }
    fn ffprobe(&self) -> Command {
        let mut cmd = command(&self.ffprobe);
        cmd.args(["-v", "error"]);
        cmd
    }
}

fn normalized_language(track: &Value) -> Result<Option<String>> {
    let Some(raw) = track["tags"].get("language") else {
        return Ok(None);
    };
    let tag = raw.as_str().context("Некорректная метка языка дорожки")?;
    if tag.is_empty() || tag.eq_ignore_ascii_case("und") {
        return Ok(None);
    }
    ensure!(
        tag.len() == 3 && tag.bytes().all(|c| c.is_ascii_alphabetic()),
        "Неподдерживаемая метка языка дорожки: {tag}"
    );
    Ok(Some(tag.to_ascii_lowercase()))
}

fn verify_metadata(
    track: &Value,
    language: Option<&str>,
    default: bool,
    forced: bool,
    allow_first_default: bool,
) -> Result<()> {
    let flags = &track["disposition"];
    let actual_default = flags["default"] == 1;
    // Muxers can choose one default when no selected track has that flag.
    // Permit only an injected default on the first row of the same kind;
    // never allow losing an explicitly requested default or forced flag.
    ensure!(
        normalized_language(track)?.as_deref() == language
            && (actual_default == default || (actual_default && allow_first_default))
            && (flags["forced"] == 1) == forced,
        "Язык или флаги дорожки не совпадают"
    );
    Ok(())
}

fn verify_av_layout(
    req: &Request,
    source: &Value,
    output: &Value,
    prepared: Option<&transcode::Prepared>,
) -> Result<()> {
    let tracks = output["streams"].as_array().context("Нет списка дорожек")?;
    ensure!(
        tracks.len() == 1 + req.audio.len() + req.soft_count(),
        "Неожиданное число дорожек"
    );
    probe::stream(output, 0, "video")?;
    if let Some(plan) = prepared {
        ensure!(
            req.encoding.is_some()
                && plan.audio.len() == req.audio.len()
                && plan.subtitles.len() == req.subtitles.len(),
            "Не совпадает план аудиодорожек"
        );
        let any_audio_default = plan.audio.iter().any(|row| row.default);
        for (ordinal, row) in plan.audio.iter().enumerate() {
            ensure!(
                row.output_ordinal == ordinal,
                "Неверный порядок аудиодорожек"
            );
            let sound = probe::stream(output, 1 + ordinal, "audio")?;
            ensure!(
                sound["codec_name"] == row.codec
                    && sound["sample_rate"] == "48000"
                    && sound["channels"].as_u64() == Some(row.channels),
                "Неверные кодек, частота или каналы аудиодорожки"
            );
            let layout = if row.channels == 1 { "mono" } else { "stereo" };
            ensure!(
                !sound["channel_layout"].is_string() || sound["channel_layout"] == layout,
                "Неверная схема каналов аудиодорожки"
            );
            if crate::audio::export::SYSTEM_AAC && row.codec == "aac" {
                ensure!(
                    sound["profile"] == "LC",
                    "Кодировщик Windows не создал профиль AAC-LC"
                );
            }
            verify_metadata(
                sound,
                row.language.as_deref(),
                row.default,
                row.forced,
                ordinal == 0 && !any_audio_default,
            )?;
        }
        let soft: Vec<_> = plan
            .subtitles
            .iter()
            .filter_map(|row| row.soft_output())
            .collect();
        ensure!(
            soft.len() == req.soft_count(),
            "Не совпадает план субтитров"
        );
        let any_sub_default = soft.iter().any(|row| row.3);
        for (ordinal, (index, codec, language, default, forced)) in soft.into_iter().enumerate() {
            ensure!(index == ordinal, "Неверный порядок субтитров");
            let track = probe::stream(output, 1 + req.audio.len() + ordinal, "subtitle")?;
            ensure!(track["codec_name"] == codec, "Неверный кодек субтитров");
            verify_metadata(
                track,
                if language == "und" {
                    None
                } else {
                    Some(language)
                },
                default,
                forced,
                ordinal == 0 && !any_sub_default,
            )?;
        }
    } else {
        ensure!(req.encoding.is_none(), "Нет плана перекодирования");
        // Quick permits at most one embedded track of each kind.
        if let Some(AudioTrack {
            source: Audio::Embedded(index),
            ..
        }) = req.audio.first()
        {
            let from = probe::stream(source, *index, "audio")?;
            let to = probe::stream(output, 1, "audio")?;
            for key in ["codec_name", "channels", "sample_rate"] {
                ensure!(
                    from[key] == to[key],
                    "При копировании изменилась аудиодорожка"
                );
            }
            verify_metadata(
                to,
                normalized_language(from)?.as_deref(),
                from["disposition"]["default"] == 1,
                from["disposition"]["forced"] == 1,
                true,
            )?;
        }
        if let Some(SubtitleTrack {
            source: Sub::Embedded(index),
            ..
        }) = req.subtitles.first()
        {
            let from = probe::stream(source, *index, "subtitle")?;
            let to = probe::stream(output, 1 + req.audio.len(), "subtitle")?;
            ensure!(
                from["codec_name"] == to["codec_name"],
                "Изменился кодек субтитров"
            );
            verify_metadata(
                to,
                normalized_language(from)?.as_deref(),
                from["disposition"]["default"] == 1,
                from["disposition"]["forced"] == 1,
                true,
            )?;
        }
    }
    Ok(())
}

fn decode_sample(
    tools: &Tools,
    path: &Path,
    ctl: &Control,
    map: &str,
    frames: &str,
    subtitle: bool,
) -> Result<()> {
    ctl.check()?;
    let mut cmd = tools.ffmpeg();
    cmd.args([
        "-threads",
        "2",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        probe::FORMATS,
        "-i",
    ])
    .arg(path)
    .args([
        "-map",
        map,
        frames,
        if subtitle { "4" } else { "1" },
        "-abort_on",
        "empty_output+empty_output_stream",
    ]);
    if subtitle {
        // Decode a few selected captions through SubRip, allowing an initial empty MOV text gap.
        cmd.args(["-c:s", "srt", "-f", "srt", "pipe:1"]);
        let cue = process::capture(&mut cmd, ctl, 512 * 1024, Duration::from_secs(60))?;
        ensure!(
            std::str::from_utf8(&cue)?.contains(" --> "),
            "Пустая дорожка субтитров"
        );
    } else {
        cmd.args(["-f", "null", "-"]);
        process::capture(&mut cmd, ctl, 1024, Duration::from_secs(60))?;
    }
    Ok(())
}

fn verify_output(
    tools: &Tools,
    req: &Request,
    source: &Value,
    path: &Path,
    ctl: &Control,
    prepared: Option<&transcode::Prepared>,
) -> Result<()> {
    let output = probe::inspect(tools, path, ctl)?;
    verify_av_layout(req, source, &output, prepared)?;
    ensure!(
        output["format"]["format_name"]
            .as_str()
            .is_some_and(|format| format.split(',').any(|f| f == req.container.muxer())),
        "Некорректный контейнер выходного файла"
    );
    let video = probe::stream(&output, 0, "video")?;
    let original = probe::stream(source, req.video, "video")?;
    if let Some(enc) = req.encoding {
        transcode::verify(req, original, video, enc)?;
    } else {
        copy::verify_side_data(original, video)?;
        for key in [
            "codec_name",
            "width",
            "height",
            "pix_fmt",
            "color_space",
            "color_primaries",
            "color_transfer",
            "color_range",
            "chroma_location",
        ] {
            ensure!(
                original[key] == video[key],
                "При копировании изменился параметр видео {key}. Выберите метод перекодирования."
            );
        }
        if !req.whole() {
            let duration = output["format"]["duration"]
                .as_str()
                .context("Нет длительности")?
                .parse::<f64>()?;
            ensure!(
                video["start_pts"] == 0
                    && (duration * 1e6 - req.output_us() as f64).abs() <= 1000.0,
                "Неточная граница быстрого копирования. Выберите перекодирование."
            );
        }
    }
    if req.chapters {
        ensure!(
            source["chapters"].as_array().map(Vec::len)
                == output["chapters"].as_array().map(Vec::len),
            "Не совпадает количество глав"
        );
    }
    // A muxer's successful exit is not proof of decodable selected streams.
    // Full decoded content/timing is checked by the synthetic fixture oracle.
    decode_sample(tools, path, ctl, "0:v:0", "-frames:v", false)?;
    for ordinal in 0..req.audio.len() {
        if req.encoding.is_some() && audio::needs_aac_preroll(req.container) {
            let expected_samples =
                i64::try_from((i128::from(req.output_us()) * 48_000 + 500_000) / 1_000_000)?;
            let sound = probe::stream(&output, 1 + ordinal, "audio")?;
            probe::verify_aac_preroll(tools, path, ordinal, sound, expected_samples, ctl)?;
        }
        decode_sample(
            tools,
            path,
            ctl,
            &format!("0:a:{ordinal}"),
            "-frames:a",
            false,
        )?;
    }
    for ordinal in 0..req.soft_count() {
        decode_sample(
            tools,
            path,
            ctl,
            &format!("0:s:{ordinal}"),
            "-frames:s",
            true,
        )?;
    }
    Ok(())
}

impl Caps {
    /// Recompute cheap eligibility on form changes. File reads and packet
    /// inspection stay on the worker, even when the form remains open.
    pub fn eligible(&self, req: &Request, w: u32, h: u32, rotation: f64) -> Result<()> {
        req.validate()?;
        self.check(req)?;
        match req.encoding {
            Some(enc) => {
                let (_, size) = geometry::plan(&req.edits, w, h, rotation, enc.size)?;
                grade::filters(req.edits.color)?;
                enc.validate(req.container, size)
            }
            None => copy::eligible(req),
        }
    }
    pub fn run(&self, req: &Request, ctl: &Control) -> Result<()> {
        self.check(req)?;
        export(&self.tools, req, ctl)
    }
}
fn export(tools: &Tools, req: &Request, ctl: &Control) -> Result<()> {
    req.validate()?;
    ctl.check()?;
    if req.color_mode == ColorMode::PreserveHdr10 {
        color::preserve_hdr10_unavailable()?;
    }
    if req.encoding.is_none() {
        copy::eligible(req)?;
    }
    req.verify_inputs()?;
    publication::local(&req.destination)?;
    let source = probe::inspect(tools, &req.source.path, ctl)?;
    probe::validate(req, &source)?;
    // Single synchronous writer fills the plan, inspection borrows it.
    // Keep all stage owners alive until publication (or error) finishes.
    let prepared = std::cell::OnceCell::new();
    publication::publish(
        req,
        ctl,
        |file| {
            let mut cmd = tools.ffmpeg();
            cmd.args([
                "-abort_on",
                "empty_output+empty_output_stream",
                "-filter_threads",
                "1",
            ]);
            match req.encoding {
                Some(enc) => {
                    let plan = transcode::configure(&mut cmd, tools, req, &source, ctl, enc)?;
                    plan.verify()?;
                    ensure!(prepared.set(plan).is_ok(), "План уже подготовлен");
                }
                None => copy::configure(&mut cmd, tools, req, &source, ctl)?,
            }
            cmd.args(["-f", req.container.muxer()]);
            process::encode(&mut cmd, file, ctl, Duration::MAX)?;
            if let Some(plan) = prepared.get() {
                plan.verify()?;
            }
            Ok(())
        },
        |path| {
            verify_output(tools, req, &source, path, ctl, prepared.get())
                .context("Проверка результата")?;
            if let Some(plan) = prepared.get() {
                plan.verify()?;
            }
            Ok(())
        },
    )?;
    tracing::info!(target:"export",job=req.id,"video published");
    Ok(())
}

#[cfg(test)]
fn test_request(path: &Path) -> Request {
    Request {
        id: 1,
        source: Input::read(path.to_owned()).unwrap(),
        video: 0,
        origin: 0,
        duration: 4_000_000,
        start: 0,
        end: 4_000_000,
        edits: VideoEdits::default(),
        container: Container::Mp4,
        rate: 1.0,
        encoding: None,
        audio: Vec::new(),
        subtitles: Vec::new(),
        color_mode: ColorMode::Sdr,
        chapters: false,
        destination: path.with_extension("out.mp4"),
    }
}

#[cfg(test)]
mod cases;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_empty_overflow_and_wrong_extension() {
        let mut req = test_request(&std::env::current_exe().unwrap());
        req.validate().unwrap();
        req.start = req.end;
        assert!(req.validate().is_err());
        req.start = 0;
        req.origin = i64::MAX;
        assert!(req.validate().is_err());
        req.origin = 0;
        req.destination.set_extension("mkv");
        assert!(req.validate().is_err());
    }
    fn audio_row(source: Audio) -> AudioTrack {
        AudioTrack {
            source,
            offset_ms: 0,
            kbps: 128,
        }
    }

    fn subtitle_row(source: Sub, mode: SubtitleMode) -> SubtitleTrack {
        SubtitleTrack {
            source,
            offset_ms: 0,
            mode,
        }
    }

    #[test]
    fn bounded_ordered_rows_reject_duplicates_offset_and_two_burns() {
        let mut req = test_request(&std::env::current_exe().unwrap());
        req.audio = (1..=8).map(|i| audio_row(Audio::Embedded(i))).collect();
        req.subtitles = (9..=16)
            .map(|i| subtitle_row(Sub::Embedded(i), SubtitleMode::Soft))
            .collect();
        req.subtitles[7].mode = SubtitleMode::Burn;
        req.validate().unwrap();
        assert_eq!(req.soft_count(), 7);
        assert!(req.has_burn());
        req.audio.push(audio_row(Audio::Embedded(17)));
        assert!(req.validate().is_err());
        req.audio.pop();
        req.audio[7].source = Audio::Embedded(1);
        assert!(req.validate().is_err());
        req.audio[7].source = Audio::Embedded(8);
        req.audio[0].offset_ms = i32::MIN;
        assert!(req.validate().is_err());
        req.audio[0].offset_ms = 60_000;
        req.audio[1].kbps = 257;
        assert!(req.validate().is_err());
        req.audio[1].kbps = 64;
        req.subtitles[0].offset_ms = -60_001;
        assert!(req.validate().is_err());
        req.subtitles[0].offset_ms = -60_000;
        req.subtitles[0].mode = SubtitleMode::Burn;
        assert!(req.validate().is_err());
        req.subtitles[0].mode = SubtitleMode::Soft;
        req.subtitles[0].source = Sub::Embedded(1); // audio index, wrong kind/duplicate
        assert!(req.validate().is_err());
        req.subtitles[0].source = Sub::Embedded(9);
        req.validate().unwrap();
        // Omission is represented by absent rows, not a sentinel track.
        req.audio.clear();
        req.subtitles.clear();
        req.validate().unwrap();
    }

    #[test]
    fn duplicate_external_identity_across_rows_is_rejected() -> Result<()> {
        let dir = crate::files::test_dir();
        let source = dir.join("source.mp4");
        let replacement = dir.join("replacement.wav");
        let alias = dir.join("alias.wav");
        std::fs::write(&source, b"source")?;
        std::fs::write(&replacement, b"audio")?;
        std::fs::hard_link(&replacement, &alias)?;
        let mut req = test_request(&source);
        req.audio = vec![audio_row(Audio::External(Input::read(
            replacement.clone(),
        )?))];
        req.validate()?;
        req.audio
            .push(audio_row(Audio::External(Input::read(alias.clone())?)));
        assert!(req.validate().is_err());
        req.audio.pop();
        req.subtitles = vec![subtitle_row(
            Sub::External(Input::read(replacement)?),
            SubtitleMode::Soft,
        )];
        assert!(req.validate().is_err());
        req.subtitles.clear();
        req.audio
            .push(audio_row(Audio::External(Input::read(source)?)));
        assert!(req.validate().is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn output_metadata_allows_only_explicit_first_default_normalization() {
        use serde_json::json;
        let output = json!({"tags":{"language":"FRA"},"disposition":{"default":1,"forced":1}});
        assert!(verify_metadata(&output, Some("fra"), false, true, true).is_ok());
        assert!(verify_metadata(&output, Some("fra"), false, true, false).is_err());
        assert!(verify_metadata(&output, Some("fra"), true, false, false).is_err());
        assert!(verify_metadata(&output, Some("eng"), true, true, false).is_err());
        let lost = json!({"tags":{"language":"und"},"disposition":{"default":0,"forced":0}});
        assert!(verify_metadata(&lost, None, false, false, false).is_ok());
        assert!(verify_metadata(&lost, None, true, false, true).is_err());
        assert!(verify_metadata(&lost, None, false, true, true).is_err());
        for tag in ["en-US", "english", "r4u", "日本語"] {
            let unsupported =
                json!({"tags":{"language":tag},"disposition":{"default":0,"forced":0}});
            assert!(normalized_language(&unsupported).is_err());
            assert!(verify_metadata(&unsupported, None, false, false, false).is_err());
        }
        for raw in [json!(123), json!(null), json!(false)] {
            let unsupported = json!({"tags":{"language":raw}});
            assert!(normalized_language(&unsupported).is_err());
        }
        for track in [
            json!({}),
            json!({"tags":{"language":""}}),
            json!({"tags":{"language":"UND"}}),
        ] {
            assert_eq!(normalized_language(&track).unwrap(), None);
        }
        assert_eq!(
            normalized_language(&json!({"tags":{"language":"ENG"}}))
                .unwrap()
                .as_deref(),
            Some("eng")
        );
    }

    #[test]
    #[ignore = "requires staged tools and wave05_fixtures.py"]
    fn quick_copy_cases() -> Result<()> {
        let root =
            PathBuf::from(std::env::var_os("KOMA_TEST_VIDEO_EXPORT").context("fixture directory")?);
        let tools = Tools::locate()?;
        let ctl = Control::default();
        let mut req = test_request(&root.join("copy.mp4"));
        req.start = 1_000_000;
        req.end = 3_000_000;
        req.destination = root.join("Копия [1–3].mp4");
        export(&tools, &req, &ctl)?;
        assert!(export(&tools, &req, &ctl).is_err());
        req.start += 1;
        req.destination = root.join("unaligned.mp4");
        assert!(export(&tools, &req, &ctl).is_err());
        assert!(!req.destination.exists());
        let mut req = test_request(&root.join("vfr.mkv"));
        req.container = Container::Mkv;
        req.destination = root.join("remux.mkv");
        req.audio = vec![AudioTrack {
            source: Audio::Embedded(2),
            offset_ms: 0,
            kbps: 128,
        }];
        req.subtitles = vec![SubtitleTrack {
            source: Sub::Embedded(4),
            offset_ms: 0,
            mode: SubtitleMode::Soft,
        }];
        req.chapters = true;
        export(&tools, &req, &ctl)
    }
}
