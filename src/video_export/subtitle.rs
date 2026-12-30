//! Render from a generated SubRip track on the output clock. No source path
//! or subtitle text is interpolated into a filter expression.
use super::{
    Container, Control, Input, Request, Sub, SubtitleMode, SubtitleTrack, Tools, probe, process,
    publication,
};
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

struct SoftOutput {
    input_index: usize,
    ordinal: usize,
    codec: &'static str,
    language: String,
    default: bool,
    forced: bool,
}

pub(super) struct Prepared {
    // Drop order matters. Remove only our unchanged scratch file, then its directory.
    _stage: StagedFile,
    _directory: Directory,
    source: Input,
    track: Input,
    burn_filter: Option<String>,
    soft: Option<SoftOutput>,
}

impl Prepared {
    /// Call after *all* input arguments and the video/audio maps are planned.
    pub(super) fn configure(&self, cmd: &mut Command) -> Vec<String> {
        if let Some(filter) = &self.burn_filter {
            // The subtitles filter truncates floating milliseconds. With
            // AVTB, 400000 ticks can evaluate just below 400 ms. Bias the
            // lookup by one tick, restoring the original PTS immediately.
            return vec!["setpts=PTS+1".into(), filter.clone(), "setpts=PTS-1".into()];
        }
        if let Some(soft) = &self.soft {
            let ordinal = soft.ordinal;
            let disposition = match (soft.default, soft.forced) {
                (true, true) => "default+forced",
                (true, false) => "default",
                (false, true) => "forced",
                (false, false) => "0",
            };
            cmd.arg("-map")
                .arg(format!("{}:0", soft.input_index))
                .arg(format!("-c:s:{ordinal}"))
                .arg(if soft.codec == "subrip" {
                    "srt"
                } else {
                    soft.codec
                })
                .arg(format!("-metadata:s:s:{ordinal}"))
                .arg(format!("language={}", soft.language))
                .arg(format!("-disposition:s:{ordinal}"))
                .arg(disposition);
        }
        Vec::new()
    }

    /// Actual output stream codec (not the FFmpeg encoder alias), metadata
    /// and relative subtitle ordinal for the exact output verifier.
    pub(super) fn soft_output(&self) -> Option<(usize, &'static str, &str, bool, bool)> {
        let soft = self.soft.as_ref()?;
        Some((
            soft.ordinal,
            soft.codec,
            &soft.language,
            soft.default,
            soft.forced,
        ))
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.source.verify()?;
        self.track.verify()
    }
}

/// Prepare immutable selected captions in request order. Only input options
/// are appended here; per-output maps/codecs are emitted by configure later.
pub(super) fn prepare(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    probe: &Value,
    ctl: &Control,
    next_input: &mut usize,
) -> Result<Vec<Prepared>> {
    ctl.check()?;
    ensure!(
        req.subtitles.len() <= 8,
        "Слишком много дорожек субтитров (максимум 8)"
    );
    ensure!(
        req.subtitles
            .iter()
            .filter(|row| row.mode == SubtitleMode::Burn)
            .count()
            <= 1,
        "Можно вшить только одну дорожку субтитров"
    );
    let mut prepared = Vec::with_capacity(req.subtitles.len());
    let mut soft_ordinal = 0;
    for row in &req.subtitles {
        let indexes = if row.mode == SubtitleMode::Soft {
            let input_index = *next_input;
            *next_input = input_index
                .checked_add(1)
                .context("Слишком много входных дорожек")?;
            let indexes = Some((input_index, soft_ordinal));
            soft_ordinal += 1;
            indexes
        } else {
            None
        };
        prepared.push(prepare_one(cmd, tools, req, probe, ctl, row, indexes)?);
    }
    Ok(prepared)
}

fn prepare_one(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    probe: &Value,
    ctl: &Control,
    row: &SubtitleTrack,
    indexes: Option<(usize, usize)>,
) -> Result<Prepared> {
    ctl.check()?;
    let (source, data, origin, metadata) = match &row.source {
        Sub::None => anyhow::bail!("Для выбранной дорожки субтитров не указан источник"),
        Sub::External(input) => {
            input.verify()?;
            ensure!(
                input
                    .path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("srt")),
                "Поддерживаются только внешние файлы SRT в UTF-8"
            );
            // A pathname can be exchanged between the first verification and
            // the open. Verify the actual handle before and after bounded IO.
            let mut file = File::open(&input.path)?;
            ensure!(
                crate::files::FileVersion::from_file(&file)? == input.version,
                "Источник субтитров изменился"
            );
            let mut data = Vec::new();
            (&mut file).take(LIMIT as u64 + 1).read_to_end(&mut data)?;
            ensure!(data.len() <= LIMIT, "Файл SRT больше 4 МиБ");
            ensure!(
                crate::files::FileVersion::from_file(&file)? == input.version,
                "Источник субтитров изменился при чтении"
            );
            input.verify()?;
            (input.clone(), data, 0, &Value::Null)
        }
        Sub::Embedded(index) => {
            req.source.verify()?;
            let stream = probe::stream(probe, *index, "subtitle")?;
            ensure!(
                stream["codec_name"] == "subrip",
                "Из встроенных субтитров поддерживается только SubRip; стилизованные и графические субтитры нельзя преобразовать"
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
            let data = process::capture(&mut extract, ctl, LIMIT, Duration::from_secs(120))?;
            req.source.verify()?;
            (req.source.clone(), data, req.origin, stream)
        }
    };
    let text = std::str::from_utf8(&data).context("Нужны субтитры SRT в UTF-8")?;
    let timed = retime(text, req, origin, row.offset_ms, ctl)?;
    ctl.check()?;
    let directory = Directory::create()?;
    let mut path = PathBuf::new();
    let stage = StagedFile::write(&directory.0.join("captions.srt"), |file, sibling| {
        path = sibling.to_owned();
        Ok(file.write_all(timed.as_bytes())?)
    })?;
    let track = Input::read(path)?;
    let (burn_filter, soft) = if row.mode == SubtitleMode::Burn {
        cmd.current_dir(&directory.0);
        let name = track
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            })
            .context("Некорректное имя временного файла субтитров")?;
        (Some(format!("subtitles=filename={name}")), None)
    } else {
        let language = metadata["tags"]["language"]
            .as_str()
            .filter(|tag| !tag.is_empty())
            .unwrap_or("und");
        ensure!(
            language.len() == 3 && language.bytes().all(|b| b.is_ascii_alphabetic()),
            "Неподдерживаемый код языка субтитров; ожидается трёхбуквенный код"
        );
        let flags = &metadata["disposition"];
        let (input_index, soft_ordinal) =
            indexes.context("Не удалось сопоставить дорожку субтитров")?;
        cmd.args(["-protocol_whitelist", "file", "-f", "srt", "-i"])
            .arg(&track.path);
        let codec = match req.container {
            Container::Mp4 => "mov_text",
            Container::Mkv => "subrip",
            Container::Webm => "webvtt",
        };
        (
            None,
            Some(SoftOutput {
                input_index,
                ordinal: soft_ordinal,
                codec,
                language: language.to_ascii_lowercase(),
                default: flags["default"] == 1,
                forced: flags["forced"] == 1,
            }),
        )
    };
    let prepared = Prepared {
        _stage: stage,
        _directory: directory,
        source,
        track,
        burn_filter,
        soft,
    };
    ctl.check()?;
    prepared.verify()?;
    Ok(prepared)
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

fn styled_caption(text: &str) -> bool {
    // HTML-style tags and ASS override blocks are interpreted differently by
    // muxers and the burn filter. Reject them rather than stripping their
    // styling or retaining dangerous renderer-specific control sequences.
    text.contains("{\\")
        || text.split('<').skip(1).any(|rest| {
            rest.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || matches!(*b, b'/' | b'!' | b'?'))
                && rest
                    .split('\n')
                    .next()
                    .is_some_and(|line| line.contains('>'))
        })
}

fn retime(text: &str, req: &Request, origin: i64, offset_ms: i32, ctl: &Control) -> Result<String> {
    use std::fmt::Write as _;
    // The supported rates are multiples of 0.5. Round only once, when
    // serializing milliseconds. Keep signed arithmetic across media zero.
    ctl.check()?;
    ensure!(text.len() <= LIMIT, "Файл SRT больше 4 МиБ");
    ensure!(
        matches!(req.rate, 0.5 | 1.0 | 1.5 | 2.0)
            && req.start >= 0
            && req.end > req.start
            && offset_ms.unsigned_abs() <= 60000,
        "Некорректный диапазон, скорость или сдвиг субтитров"
    );
    let divisor = (req.rate * 2.0) as i128 * 500;
    ensure!(divisor > 0, "Недопустимая скорость");
    let relative = |us: u64| {
        let shifted = i128::from(us) - i128::from(origin) + i128::from(offset_ms) * 1000;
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
        ctl.check()?;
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
        ensure!(
            !styled_caption(&cue.text),
            "Блок субтитров №{} содержит неподдерживаемое оформление или позиционирование",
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
        let text = "1\n00:00:03,250 --> 00:00:03,900\nOne\n\n2\n00:00:05,000 --> 00:00:05,700\nTwo\n\n3\n00:00:05,400 --> 00:00:05,900\nOutside\n";
        assert_eq!(
            retime(text, &req, 3_000_000, 100, &Control::default()).unwrap(),
            "1\n00:00:00,000 --> 00:00:00,250\nOne\n\n2\n00:00:00,800 --> 00:00:01,000\nTwo\n\n"
        );
    }

    #[test]
    fn external_offset_bom_and_invalid_cues() {
        let mut req = test_request(&std::env::current_exe().unwrap());
        req.rate = 0.5;
        let text = "\u{feff}1\r\n00:00:00,100 --> 00:00:00,900\r\nТест\r\n";
        assert_eq!(
            retime(text, &req, 0, -300, &Control::default()).unwrap(),
            "1\n00:00:00,000 --> 00:00:01,200\nТест\n\n"
        );
        assert!(retime(text, &req, 900_000, -300, &Control::default()).is_err());
        assert!(retime("1\ninvalid\ntext", &req, 0, 0, &Control::default()).is_err());
        assert!(
            retime(
                "1\n00:00:01,500 --> 00:00:01,100\ntext",
                &req,
                0,
                0,
                &Control::default()
            )
            .is_err()
        );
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
            assert!(retime(&damaged, &req, 0, 0, &Control::default()).is_err());
        }
        let unnumbered = format!("{timing}\nOne\nTwo");
        assert_eq!(
            retime(&unnumbered, &req, 0, 0, &Control::default()).unwrap(),
            format!("1\n{unnumbered}\n\n")
        );
    }

    #[test]
    fn independent_soft_rows_keep_input_and_output_ordinals_around_burn() -> Result<()> {
        let exe = std::env::current_exe()?;
        let mut req = test_request(&exe);
        req.rate = 2.0;
        req.container = Container::Mkv;
        let tools = Tools {
            ffmpeg: exe.clone(),
            ffprobe: exe,
        };
        let dir = crate::files::test_dir();
        let paths = [
            dir.join("first.srt"),
            dir.join("burn, ['x'].srt"),
            dir.join("last.srt"),
        ];
        for (i, path) in paths.iter().enumerate() {
            fs::write(
                path,
                format!("1\n00:00:00,500 --> 00:00:01,500\nRow {i}\n\n"),
            )?;
        }
        req.subtitles = paths
            .iter()
            .zip([SubtitleMode::Soft, SubtitleMode::Burn, SubtitleMode::Soft])
            .zip([500, 0, -500])
            .map(|((path, mode), offset_ms)| {
                Ok(SubtitleTrack {
                    source: Sub::External(Input::read(path.clone())?),
                    offset_ms,
                    mode,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut cmd = tools.ffmpeg();
        let mut next_input = 3; // media input and two already-prepared external audio inputs
        let prepared = prepare(
            &mut cmd,
            &tools,
            &req,
            &Value::Null,
            &Control::default(),
            &mut next_input,
        )?;
        assert_eq!(next_input, 5);
        assert_eq!(prepared.len(), 3);
        assert_eq!(
            prepared[0].soft_output(),
            Some((0, "subrip", "und", false, false))
        );
        assert_eq!(prepared[1].soft_output(), None);
        assert_eq!(
            prepared[2].soft_output(),
            Some((1, "subrip", "und", false, false))
        );
        for row in &prepared {
            row.verify()?;
        }
        let input_args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            input_args.iter().filter(|arg| arg.as_str() == "-i").count(),
            2
        );
        assert!(!input_args.iter().any(|arg| arg == "-map"));
        assert_eq!(
            fs::read_to_string(&prepared[0].track.path)?,
            "1\n00:00:00,500 --> 00:00:01,000\nRow 0\n\n"
        );
        assert_eq!(
            fs::read_to_string(&prepared[1].track.path)?,
            "1\n00:00:00,250 --> 00:00:00,750\nRow 1\n\n"
        );
        assert_eq!(
            fs::read_to_string(&prepared[2].track.path)?,
            "1\n00:00:00,000 --> 00:00:00,500\nRow 2\n\n"
        );
        let filters = prepared
            .iter()
            .flat_map(|row| row.configure(&mut cmd))
            .collect::<Vec<_>>();
        assert_eq!(filters.len(), 3);
        assert!(filters[1].starts_with("subtitles=filename=.koma-"));
        assert!(!filters[1].contains("burn"));
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let maps = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect::<Vec<_>>();
        assert_eq!(maps, ["3:0", "4:0"]);
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c:s:0" && pair[1] == "srt")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c:s:1" && pair[1] == "srt")
        );
        let scratch_dirs = prepared
            .iter()
            .map(|row| row._directory.0.clone())
            .collect::<Vec<_>>();
        fs::write(&paths[2], "changed external source")?;
        assert!(prepared[2].verify().is_err());
        drop(prepared);
        assert!(scratch_dirs.iter().all(|path| !path.exists()));
        for path in paths {
            fs::remove_file(path)?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn rejects_bad_selection_and_cancellation_before_allocating_inputs() -> Result<()> {
        let exe = std::env::current_exe()?;
        let tools = Tools {
            ffmpeg: exe.clone(),
            ffprobe: exe.clone(),
        };
        let mut req = test_request(&exe);
        let row = |index, mode| SubtitleTrack {
            source: Sub::Embedded(index),
            offset_ms: 0,
            mode,
        };
        let mut cmd = tools.ffmpeg();
        let mut next_input = 1;
        let ctl = Control::default();
        req.subtitles = (0..9).map(|i| row(i, SubtitleMode::Soft)).collect();
        assert!(prepare(&mut cmd, &tools, &req, &Value::Null, &ctl, &mut next_input).is_err());
        req.subtitles = vec![row(3, SubtitleMode::Burn), row(4, SubtitleMode::Burn)];
        assert!(prepare(&mut cmd, &tools, &req, &Value::Null, &ctl, &mut next_input).is_err());
        req.subtitles = vec![row(3, SubtitleMode::Burn)];
        for codec in ["ass", "hdmv_pgs_subtitle"] {
            let probe = serde_json::json!({"streams":[{"index":3,"codec_type":"subtitle","codec_name":codec}]});
            assert!(prepare(&mut cmd, &tools, &req, &probe, &ctl, &mut next_input).is_err());
        }
        ctl.cancel.store(true, Ordering::Release);
        assert!(prepare(&mut cmd, &tools, &req, &Value::Null, &ctl, &mut next_input).is_err());
        assert_eq!(next_input, 1);
        assert!(!cmd.get_args().any(|arg| arg == "-i"));
        assert!(cmd.get_current_dir().is_none());
        Ok(())
    }

    #[test]
    fn changed_generated_captions_fail_identity_check_without_removing_changed_file() -> Result<()>
    {
        let exe = std::env::current_exe()?;
        let tools = Tools {
            ffmpeg: exe.clone(),
            ffprobe: exe.clone(),
        };
        let mut req = test_request(&exe);
        let dir = crate::files::test_dir();
        let original = dir.join("source.srt");
        let text = "1\n00:00:00,000 --> 00:00:01,000\nOriginal caption\n\n";
        fs::write(&original, text)?;
        req.subtitles = vec![SubtitleTrack {
            source: Sub::External(Input::read(original.clone())?),
            offset_ms: 0,
            mode: SubtitleMode::Soft,
        }];
        let mut cmd = tools.ffmpeg();
        let mut next_input = 1;
        let rows = prepare(
            &mut cmd,
            &tools,
            &req,
            &Value::Null,
            &Control::default(),
            &mut next_input,
        )?;
        let staged = rows[0].track.path.clone();
        let scratch = rows[0]._directory.0.clone();
        fs::write(&staged, b"Changed")?;
        assert!(rows[0].verify().is_err());
        drop(rows);
        assert_eq!(fs::read(&staged)?, b"Changed");
        assert_eq!(fs::read_to_string(&original)?, text);
        // These are the exact disposable paths created by this test, not a
        // recursive cleanup of an unverified directory.
        fs::remove_file(staged)?;
        fs::remove_dir(scratch)?;
        fs::remove_file(original)?;
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn reject_styled_or_bitmap_tracks_instead_of_silently_stripping() {
        let req = test_request(&std::env::current_exe().unwrap());
        for body in [
            "<i>Styled</i>",
            "<font color='red'>Color</font>",
            r"{\an8}Position",
            "<custom>Unknown</custom>",
        ] {
            let text = format!("1\n00:00:00,100 --> 00:00:00,900\n{body}\n");
            assert!(retime(&text, &req, 0, 0, &Control::default()).is_err());
        }
        assert!(
            retime(
                "1\n00:00:00,100 --> 00:00:00,900\n2 < 3 and 4 > 3\n",
                &req,
                0,
                0,
                &Control::default()
            )
            .is_ok()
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
        req.subtitles = vec![SubtitleTrack {
            source: Sub::External(Input::read(path.clone())?),
            offset_ms: 0,
            mode: SubtitleMode::Burn,
        }];
        let mut cmd = tools.ffmpeg();
        let mut next_input = 1;
        let prepared = prepare(
            &mut cmd,
            &tools,
            &req,
            &Value::Null,
            &Control::default(),
            &mut next_input,
        )?;
        assert_eq!(next_input, 1);
        let track = &prepared[0];
        let scratch = cmd.get_current_dir().unwrap().to_owned();
        track.verify()?;
        let filters = track.configure(&mut cmd);
        assert!(filters[1].starts_with("subtitles=filename=.koma-"));
        assert!(!filters[1].contains("Кадр"));
        drop(prepared);
        assert!(!scratch.exists());
        assert_eq!(fs::read_to_string(&path)?, text);
        fs::remove_file(path)?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}
