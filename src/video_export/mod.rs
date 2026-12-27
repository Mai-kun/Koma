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
mod transcode;

pub use caps::Caps;
pub use encoder::{Encoder, Encoding};
pub use job::{Completion, Job};
mod probe;
mod process;
mod publication;

use crate::{files::FileVersion, video_tools::VideoEdits};
use anyhow::{Context, Result, bail, ensure};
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
#[derive(Clone, Debug)]
pub enum Audio {
    None,
    Embedded(usize),
    External(Input),
}
#[derive(Clone, Debug)]
pub enum Sub {
    None,
    Embedded(usize),
    External(Input),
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
    pub audio_kbps: u32,
    pub rate: f64,
    pub audio: Audio,
    pub audio_ms: i32,
    pub sub: Sub,
    pub burn: bool,
    pub sub_ms: i32,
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
            [0.5, 1.0, 1.5, 2.0].contains(&self.rate)
                && self.audio_ms.unsigned_abs() <= 60000
                && self.sub_ms.unsigned_abs() <= 60000,
            "Недопустимая скорость или сдвиг дорожки"
        );
        ensure!(
            !self.burn || !matches!(self.sub, Sub::None),
            "Выберите субтитры для наложения"
        );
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
fn command(path: &Path) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new(path);
        cmd.creation_flags(0x08000000);
        cmd
    }
    #[cfg(not(windows))]
    Command::new(path)
}
impl Tools {
    // Don't hand Windows a bare executable name. Only a sibling pair in an
    // absolute PATH entry is eligible, never an implicit current directory.
    fn locate() -> Result<Self> {
        let cwd = std::env::current_dir()?.canonicalize()?;
        let exe = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            if !dir.is_absolute() || !dir.join(exe("ffmpeg")).is_file() {
                continue;
            }
            if dir.canonicalize().is_ok_and(|path| path != cwd) {
                let ffprobe = dir.join(exe("ffprobe"));
                if ffprobe.is_file() {
                    return Ok(Self {
                        ffmpeg: dir.join(exe("ffmpeg")),
                        ffprobe,
                    });
                }
            }
        }
        bail!("Нужны ffmpeg и ffprobe из одного каталога в PATH")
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

fn verify_output(
    tools: &Tools,
    req: &Request,
    source: &Value,
    path: &Path,
    ctl: &Control,
) -> Result<()> {
    let output = probe::inspect(tools, path, ctl)?;
    let tracks = output["streams"].as_array().context("Нет потоков")?;
    let audio = !matches!(req.audio, Audio::None);
    let soft = !matches!(req.sub, Sub::None) && !req.burn;
    ensure!(
        tracks.len() == 1 + usize::from(audio) + usize::from(soft),
        "Изменился состав потоков"
    );
    ensure!(
        output["format"]["format_name"]
            .as_str()
            .is_some_and(|format| format.split(',').any(|f| f == req.container.muxer())),
        "Неожиданный контейнер результата"
    );
    let video = probe::stream(&output, 0, "video")?;
    let original = probe::stream(source, req.video, "video")?;
    if audio {
        probe::stream(&output, 1, "audio")?;
    }
    if soft {
        probe::stream(&output, 1 + usize::from(audio), "subtitle")?;
    }
    if let Some(enc) = req.encoding {
        transcode::verify(req, original, video, enc)?;
        if audio {
            let sound = probe::stream(&output, 1, "audio")?;
            ensure!(
                sound["codec_name"]
                    == if req.container == Container::Webm {
                        "opus"
                    } else {
                        "aac"
                    }
                    && sound["sample_rate"] == "48000",
                "Ошибка формата звука"
            );
        }
        if soft {
            let codec = match req.container {
                Container::Mkv => "subrip",
                Container::Mp4 => "mov_text",
                Container::Webm => "webvtt",
            };
            ensure!(
                probe::stream(&output, 1 + usize::from(audio), "subtitle")?["codec_name"] == codec,
                "Не сохранены субтитры"
            );
        }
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
                "При копировании изменилось поле {key}. Выберите другой контейнер."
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
                "Контейнер изменил границы копирования. Выберите перекодирование"
            );
        }
    }
    if req.chapters {
        ensure!(
            source["chapters"].as_array().map(Vec::len)
                == output["chapters"].as_array().map(Vec::len),
            "Не удалось сохранить главы"
        );
    }
    // A successful muxer's exit alone does not establish a decodable stage.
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
        "0:v:0",
        "-frames:v",
        "1",
        "-abort_on",
        "empty_output",
        "-f",
        "null",
        "-",
    ]);
    process::capture(&mut cmd, ctl, 1024, Duration::from_secs(60))?;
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
    req.verify_inputs()?;
    publication::local(&req.destination)?;
    let source = probe::inspect(tools, &req.source.path, ctl)?;
    probe::validate(req, &source)?;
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
            let subs = match req.encoding {
                Some(enc) => transcode::configure(&mut cmd, tools, req, &source, ctl, enc)?,
                None => {
                    copy::configure(&mut cmd, tools, req, &source, ctl)?;
                    None
                }
            };
            cmd.args(["-f", req.container.muxer()]);
            process::encode(&mut cmd, file, ctl, Duration::MAX)?;
            if let Some(subs) = subs {
                subs.verify()?;
            }
            Ok(())
        },
        |path| verify_output(tools, req, &source, path, ctl).context("Проверка результата"),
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
        audio_kbps: 128,
        audio: Audio::None,
        audio_ms: 0,
        sub: Sub::None,
        burn: false,
        sub_ms: 0,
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
        req.audio = Audio::Embedded(2);
        req.sub = Sub::Embedded(4);
        req.chapters = true;
        export(&tools, &req, &ctl)
    }
}
