//! Render from a generated SubRip track on the output clock. No source path
//! or subtitle text is interpolated into a filter expression.
use super::{Container, Control, Input, Request, Sub, Tools, probe, process, publication};
use crate::{files::StagedFile, media::subtitles::parse_srt};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const LIMIT: usize = 4 * 1024 * 1024;

struct Directory(PathBuf);
impl Directory {
    fn create() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
            builder
        };
        let parent = std::env::temp_dir();
        for _ in 0..64 {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("koma-srt-{}-{seq}", std::process::id()));
            publication::local(&dir)?;
            match builder.create(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                result => result.context("Не удалось создать папку для субтитров")?,
            }
            return Ok(Self(dir));
        }
        anyhow::bail!("Не найдено свободное имя временной папки для субтитров")
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        // Never recursively delete a directory that gained another entry.
        if let Err(err) = fs::remove_dir(&self.0) {
            tracing::warn!(%err, "Не удалось удалить временную папку субтитров");
        }
    }
}

pub(super) struct Prepared {
    // Drop order matters. Remove only our unchanged scratch file, then its directory.
    _stage: StagedFile,
    _directory: Directory,
    track: Input,
    burn_filter: Option<String>,
    codec: &'static str,
    language: String,
    disposition: &'static str,
}

impl Prepared {
    pub(super) fn configure(&self, cmd: &mut Command) -> Vec<String> {
        if let Some(filter) = &self.burn_filter {
            // The subtitles filter truncates floating milliseconds. With
            // AVTB, 400000 ticks can evaluate just below 400 ms. Bias the
            // lookup by one tick, restoring the original PTS immediately.
            return vec!["setpts=PTS+1".into(), filter.clone(), "setpts=PTS-1".into()];
        }
        cmd.args(["-map", "1:0", "-c:s", self.codec, "-metadata:s:s:0"])
            .arg(format!("language={}", self.language))
            .args(["-disposition:s:0", self.disposition]);
        Vec::new()
    }
    pub(super) fn verify(&self) -> Result<()> {
        self.track.verify()
    }
}

pub(super) fn prepare(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    probe: &Value,
    ctl: &Control,
) -> Result<Option<Prepared>> {
    ctl.check()?;
    let (data, origin, metadata) = match &req.sub {
        Sub::None => return Ok(None),
        Sub::External(input) => {
            input.verify()?;
            let mut data = Vec::new();
            File::open(&input.path)?
                .take(LIMIT as u64 + 1)
                .read_to_end(&mut data)?;
            ensure!(data.len() <= LIMIT, "Файл SRT больше 4 МиБ");
            (data, 0, &Value::Null)
        }
        Sub::Embedded(index) => {
            let stream = probe::stream(probe, *index, "subtitle")?;
            ensure!(
                stream["codec_name"] == "subrip",
                "При перекодировании поддерживаются только субтитры SubRip (SRT)"
            );
            let mut extract = tools.ffmpeg();
            extract
                .args([
                    "-copyts",
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    probe::FORMATS,
                    "-i",
                ])
                .arg(&req.source.path)
                .arg("-map")
                .arg(format!("0:{index}"))
                .args(["-c:s", "copy", "-f", "srt", "pipe:1"]);
            (
                process::capture(&mut extract, ctl, LIMIT, Duration::from_secs(120))?,
                req.origin,
                stream,
            )
        }
    };
    let text = std::str::from_utf8(&data).context("Нужны субтитры SRT в UTF-8")?;
    let timed = retime(text, req, origin)?;
    ctl.check()?;
    let directory = Directory::create()?;
    let mut path = PathBuf::new();
    let stage = StagedFile::write(&directory.0.join("captions.srt"), |file, sibling| {
        path = sibling.to_owned();
        Ok(file.write_all(timed.as_bytes())?)
    })?;
    let track = Input::read(path)?;
    let burn_filter = if req.burn {
        cmd.current_dir(&directory.0);
        let name = track
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            })
            .context("Недопустимое имя временной дорожки")?;
        Some(format!("subtitles=filename={name}"))
    } else {
        cmd.args(["-protocol_whitelist", "file", "-f", "srt", "-i"])
            .arg(&track.path);
        None
    };
    let language = metadata["tags"]["language"]
        .as_str()
        .filter(|tag| tag.len() == 3 && tag.bytes().all(|b| b.is_ascii_alphabetic()))
        .unwrap_or("und")
        .to_owned();
    let flags = &metadata["disposition"];
    let disposition = match (flags["default"] == 1, flags["forced"] == 1) {
        (true, true) => "default+forced",
        (true, false) => "default",
        (false, true) => "forced",
        (false, false) => "0",
    };
    let codec = match req.container {
        Container::Mp4 => "mov_text",
        Container::Mkv => "srt",
        Container::Webm => "webvtt",
    };
    Ok(Some(Prepared {
        _stage: stage,
        _directory: directory,
        track,
        burn_filter,
        codec,
        language,
        disposition,
    }))
}

fn timestamp(ms: i128) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn retime(text: &str, req: &Request, origin: i64) -> Result<String> {
    use std::fmt::Write as _;
    // The supported rates are multiples of 0.5. Round only once, when
    // serializing milliseconds. Keep signed arithmetic across media zero.
    let divisor = (req.rate * 2.0) as i128 * 500;
    ensure!(divisor > 0, "Недопустимая скорость");
    let relative = |us: u64| {
        let shifted = i128::from(us) - i128::from(origin) + i128::from(req.sub_ms) * 1000;
        let clipped =
            shifted.clamp(i128::from(req.start), i128::from(req.end)) - i128::from(req.start);
        (clipped + divisor / 2) / divisor
    };
    let mut out = String::new();
    let mut count = 0;
    let normalized = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    ensure!(
        !normalized.contains(['\0', '\r']),
        "Повреждённые субтитры SRT"
    );
    for (n, block) in normalized
        .split("\n\n")
        .filter(|s| !s.trim().is_empty())
        .enumerate()
    {
        ensure!(
            n < 50_000 && block.len() <= 65_536,
            "Слишком много строк или слишком длинная реплика SRT"
        );
        // Playback skips malformed lines and stops at whitespace-only lines.
        // Do not publish a partial cue when the parser silently recovers.
        let mut lines = block.trim().lines();
        let mut timing = lines.next().unwrap_or_default();
        if timing.trim().bytes().all(|b| b.is_ascii_digit()) {
            timing = lines.next().unwrap_or_default();
        }
        ensure!(
            timing.matches("-->").count() == 1
                && lines.all(|line| !line.trim().is_empty() && !line.contains("-->")),
            "Некорректная реплика SRT №{}",
            n + 1
        );
        let cues = parse_srt(block);
        let [cue] = cues.as_slice() else {
            anyhow::bail!("Некорректная реплика SRT №{}", n + 1);
        };
        ensure!(
            cue.end_us > cue.start_us,
            "Проверьте границы реплики SRT №{}",
            n + 1
        );
        let (a, b) = (relative(cue.start_us), relative(cue.end_us));
        if b > a {
            count += 1;
            writeln!(
                out,
                "{count}\n{} --> {}\n{}\n",
                timestamp(a),
                timestamp(b),
                cue.text
            )?;
            ensure!(out.len() <= LIMIT, "Субтитры больше 4 МиБ");
        }
    }
    ensure!(
        count > 0,
        "В выбранном отрезке нет субтитров. Измените границы или отключите дорожку"
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::test_request;
    use super::*;

    #[test]
    fn clips_both_edges_before_rate_conversion() {
        let mut req = test_request(&std::env::current_exe().unwrap());
        req.start = 500_000;
        req.end = 2_500_000;
        req.rate = 2.;
        req.sub_ms = 100;
        let text = "1\n00:00:03,250 --> 00:00:03,900\nOne\n\n2\n00:00:05,000 --> 00:00:05,700\nTwo\n\n3\n00:00:05,400 --> 00:00:05,900\nOutside\n";
        assert_eq!(
            retime(text, &req, 3_000_000).unwrap(),
            "1\n00:00:00,000 --> 00:00:00,250\nOne\n\n2\n00:00:00,800 --> 00:00:01,000\nTwo\n\n"
        );
    }

    #[test]
    fn external_offset_bom_and_invalid_cues() {
        let mut req = test_request(&std::env::current_exe().unwrap());
        req.sub_ms = -300;
        req.rate = 0.5;
        let text = "\u{feff}1\r\n00:00:00,100 --> 00:00:00,900\r\nТест\r\n";
        assert_eq!(
            retime(text, &req, 0).unwrap(),
            "1\n00:00:00,000 --> 00:00:01,200\nТест\n\n"
        );
        assert!(retime(text, &req, 900_000).is_err());
        assert!(retime("1\ninvalid\ntext", &req, 0).is_err());
        assert!(retime("1\n00:00:01,500 --> 00:00:01,100\ntext", &req, 0).is_err());
    }

    #[test]
    fn reject_partial_cues_without_silently_discarding_text() {
        let req = test_request(&std::env::current_exe().unwrap());
        let timing = "00:00:00,100 --> 00:00:00,900";
        for damaged in [
            format!("1\nbad --> data\nLost\n2\n{timing}\nKept"),
            format!("1\n{timing} --> invalid\nKept"),
            format!("1\n{timing}\nKept\n \nLost"),
        ] {
            assert!(retime(&damaged, &req, 0).is_err());
        }
        let unnumbered = format!("{timing}\nOne\nTwo");
        assert_eq!(
            retime(&unnumbered, &req, 0).unwrap(),
            format!("1\n{unnumbered}\n\n")
        );
    }

    #[test]
    fn burn_uses_generated_basename_and_removes_only_our_scratch_file() -> Result<()> {
        let exe = std::env::current_exe()?;
        let mut req = test_request(&exe);
        let tools = Tools {
            ffmpeg: exe.clone(),
            ffprobe: exe,
        };
        let dir = crate::files::test_dir();
        let path = dir.join("Кадр, ['x'].srt");
        let text = "1\n00:00:00,000 --> 00:00:01,000\nСубтитры\n\n";
        fs::write(&path, text)?;
        req.sub = Sub::External(Input::read(path.clone())?);
        req.burn = true;
        let mut cmd = tools.ffmpeg();
        let track = prepare(&mut cmd, &tools, &req, &Value::Null, &Control::default())?.unwrap();
        let scratch = cmd.get_current_dir().unwrap().to_owned();
        track.verify()?;
        let filters = track.configure(&mut cmd);
        assert!(filters[1].starts_with("subtitles=filename=.koma-"));
        assert!(!filters[1].contains("Кадр"));
        drop(track);
        assert!(!scratch.exists());
        assert_eq!(fs::read_to_string(&path)?, text);
        fs::remove_file(path)?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}
