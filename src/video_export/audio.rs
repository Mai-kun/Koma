//! Advanced export preserves an ordered set of independently mapped audio tracks.
//! The live playback mixer, EQ, device and delay have no role in this timeline.
use super::{Audio, AudioTrack, Container, Control, Input, Request, Tools, probe};
use crate::audio::export::{AAC_ENCODER, check_aac};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::process::Command;

impl Container {
    /// Effective audio codec for transcoding (Quick retains the source).
    pub fn transcode_audio_codec(self) -> &'static str {
        match self {
            Self::Mp4 => "aac",
            Self::Mkv | Self::Webm => "opus",
        }
    }
}

pub(super) fn encoder(container: Container) -> &'static str {
    if container.transcode_audio_codec() == "aac" {
        AAC_ENCODER
    } else {
        "libopus"
    }
}

pub(super) fn needs_aac_preroll(container: Container) -> bool {
    crate::audio::export::SYSTEM_AAC && container == Container::Mp4
}

pub(super) const AAC_PREROLL: i64 = 1024;
// The pinned system AAC encoder/decoder suppresses the initial 10 ms without
// preroll. MP4 edit lists preserve the negative first packet and exact skip.
pub(super) const AAC_PREROLL_FILTER: &str =
    "asetpts=N/SR/TB+1024/SR/TB,aresample=48000:async=1:first_pts=0,asetpts=N/SR/TB-1024/SR/TB";

#[derive(Clone, Debug)]
pub(super) struct PreparedAudio {
    pub input_index: usize,
    pub stream_index: usize,
    pub output_ordinal: usize,
    pub origin: i64,
    pub offset_ms: i32,
    pub kbps: u32,
    pub channels: u64,
    pub language: Option<String>,
    pub default: bool,
    pub forced: bool,
    /// Output codec name as reported by ffprobe (not the encoder implementation).
    pub codec: &'static str,
}

fn replacement_index(data: &Value) -> Result<usize> {
    let mut tracks = data["streams"]
        .as_array()
        .context("Нет списка потоков")?
        .iter()
        .filter(|s| s["codec_type"] == "audio");
    let first = tracks.next().context("В файле замены нет аудио")?;
    ensure!(
        tracks.next().is_none(),
        "Файл замены должен содержать ровно один аудиопоток"
    );
    first["index"]
        .as_u64()
        .and_then(|i| usize::try_from(i).ok())
        .context("Некорректный абсолютный номер аудиопотока")
}

fn filter(req: &Request, origin: i64, offset_ms: i32) -> Result<String> {
    ensure!(
        offset_ms.unsigned_abs() <= 60_000 && [0.5, 1.0, 1.5, 2.0].contains(&req.rate),
        "Недопустимое смещение или скорость аудио"
    );
    // -copyts retains the shared video clock. For a replacement, align its
    // own stream origin to video zero. Positive offset delays before scaling.
    let shift = origin
        .checked_add(req.start)
        .and_then(|time| time.checked_sub(i64::from(offset_ms) * 1000))
        .context("Переполнение временного смещения аудио")?;
    let duration = req
        .end
        .checked_sub(req.start)
        .context("Некорректная длительность аудио")?;
    // Varispeed changes pitch. Round once to a whole output sample at 48 kHz.
    let speed_hz = (48_000.0 * req.rate) as i64;
    let numerator = i128::from(duration) * 48_000 * 48_000;
    let denominator = i128::from(speed_hz) * 1_000_000;
    let count = (numerator + denominator / 2) / denominator;
    ensure!(count > 0, "Выбранный отрезок короче одного отсчёта");
    let mut chain = format!(
        "asetpts=PTS-({shift})/1000000/TB,atrim=start=0:end={duration}us,aresample=48000:async=1:first_pts=0"
    );
    if speed_hz != 48_000 {
        chain.push_str(&format!(",asetrate={speed_hz},aresample=48000"));
    }
    // apad emits small blocks even when the audio ends before the selection.
    chain.push_str(&format!(
        ",apad=whole_len={count},atrim=end_sample={count},asetpts=N/SR/TB"
    ));
    if needs_aac_preroll(req.container) {
        chain.push(',');
        chain.push_str(AAC_PREROLL_FILTER);
    }
    Ok(chain)
}

fn append_input(cmd: &mut Command, file: &Input, next_input: &mut usize) -> Result<usize> {
    let index = *next_input;
    ensure!(index > 0, "Нулевой вход зарезервирован для исходного видео");
    *next_input = index.checked_add(1).context("Слишком много входов")?;
    cmd.args([
        "-threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        probe::FORMATS,
        "-i",
    ])
    .arg(&file.path);
    Ok(index)
}

/// Prepare the entire audio selection, adding only input arguments. The
/// transcode coordinator must finish all audio/subtitle input preparation
/// before emitting any output mapping or stream-specific output settings.
pub(super) fn prepare(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    source: &Value,
    ctl: &Control,
    next_input: &mut usize,
) -> Result<Vec<PreparedAudio>> {
    prepare_with(cmd, req, source, next_input, |file| {
        probe::inspect(tools, &file.path, ctl)
    })
}

fn prepare_with(
    cmd: &mut Command,
    req: &Request,
    source: &Value,
    next_input: &mut usize,
    mut inspect: impl FnMut(&Input) -> Result<Value>,
) -> Result<Vec<PreparedAudio>> {
    ensure!(
        req.audio.len() <= 8,
        "Можно экспортировать не более восьми аудиодорожек"
    );
    let mut prepared = Vec::with_capacity(req.audio.len());
    for (output_ordinal, track) in req.audio.iter().enumerate() {
        let external;
        let (input_index, index, audio, origin) = match &track.source {
            Audio::Embedded(index) => (
                0,
                *index,
                probe::stream(source, *index, "audio")?,
                req.origin,
            ),
            Audio::External(file) => {
                file.verify()?;
                external = inspect(file)?;
                let index = replacement_index(&external)?;
                let audio = probe::stream(&external, index, "audio")?;
                let origin = probe::origin(audio)?;
                file.verify()?;
                (append_input(cmd, file, next_input)?, index, audio, origin)
            }
        };
        prepared.push(plan_row(
            req,
            track,
            output_ordinal,
            input_index,
            index,
            audio,
            origin,
        )?);
    }
    Ok(prepared)
}

fn plan_row(
    req: &Request,
    track: &AudioTrack,
    output_ordinal: usize,
    input_index: usize,
    stream_index: usize,
    audio: &Value,
    origin: i64,
) -> Result<PreparedAudio> {
    let channels = audio["channels"].as_u64().unwrap_or_default();
    ensure!(
        matches!(channels, 1 | 2),
        "Поддерживается только моно или стерео без сведения дорожек"
    );
    if let Some(layout) = audio["channel_layout"].as_str() {
        ensure!(
            matches!(
                (channels, layout),
                (1, "mono") | (2, "stereo") | (_, "unknown")
            ),
            "Неподдерживаемая раскладка аудиоканалов без сведения"
        );
    }
    ensure!(
        (64..=256).contains(&track.kbps),
        "Битрейт аудио должен быть 64–256 кбит/с"
    );
    // Validate timeline before execution, not only when emitting the chain.
    filter(req, origin, track.offset_ms)?;
    let codec = req.container.transcode_audio_codec();
    if codec == "aac" {
        check_aac(48_000, channels, track.kbps)?;
    }
    let language = match audio.get("tags").and_then(|tags| tags.get("language")) {
        None => None,
        Some(value) => {
            let code = value.as_str().context("Некорректный язык аудиопотока")?;
            ensure!(
                code.is_empty()
                    || (code.len() == 3 && code.bytes().all(|c| c.is_ascii_alphabetic())),
                "Неподдерживаемый код языка аудиопотока: {code}"
            );
            if code.is_empty() || code.eq_ignore_ascii_case("und") {
                None
            } else {
                Some(code.to_ascii_lowercase())
            }
        }
    };
    let flags = &audio["disposition"];
    Ok(PreparedAudio {
        input_index,
        stream_index,
        output_ordinal,
        origin,
        offset_ms: track.offset_ms,
        kbps: track.kbps,
        channels,
        language,
        default: flags["default"] == 1,
        forced: flags["forced"] == 1,
        codec,
    })
}

pub(super) fn configure(
    cmd: &mut Command,
    req: &Request,
    prepared: &[PreparedAudio],
) -> Result<()> {
    ensure!(
        prepared.len() == req.audio.len(),
        "Подготовленные аудиодорожки не соответствуют запросу"
    );
    if prepared.is_empty() {
        cmd.arg("-an");
        return Ok(());
    }
    for (ordinal, (plan, track)) in prepared.iter().zip(&req.audio).enumerate() {
        ensure!(
            plan.output_ordinal == ordinal
                && plan.offset_ms == track.offset_ms
                && plan.kbps == track.kbps
                && match &track.source {
                    Audio::Embedded(i) => plan.input_index == 0 && plan.stream_index == *i,
                    Audio::External(_) => plan.input_index > 0,
                },
            "Подготовка не соответствует порядку выбранных аудиопотоков"
        );
        let codec = encoder(req.container);
        ensure!(
            plan.codec == req.container.transcode_audio_codec(),
            "Подготовленные аудиопотоки не соответствуют выходному контейнеру"
        );
        let disposition = match (plan.default, plan.forced) {
            (true, true) => "default+forced",
            (true, false) => "default",
            (false, true) => "forced",
            _ => "0",
        };
        cmd.arg("-map")
            .arg(format!("{}:{}", plan.input_index, plan.stream_index))
            .arg(format!("-filter:a:{ordinal}"))
            .arg(filter(req, plan.origin, plan.offset_ms)?)
            .arg(format!("-c:a:{ordinal}"))
            .arg(codec)
            .arg(format!("-threads:a:{ordinal}"))
            .arg("1")
            .arg(format!("-b:a:{ordinal}"))
            .arg(format!("{}k", plan.kbps))
            .arg(format!("-disposition:a:{ordinal}"))
            .arg(disposition)
            .arg(format!("-metadata:s:a:{ordinal}"))
            .arg(format!(
                "language={}",
                plan.language.as_deref().unwrap_or("und")
            ));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> Request {
        let mut req = super::super::test_request(&std::env::current_exe().unwrap());
        req.video = 3;
        req
    }

    fn row(source: Audio, offset_ms: i32, kbps: u32) -> AudioTrack {
        AudioTrack {
            source,
            offset_ms,
            kbps,
        }
    }

    #[test]
    fn audio_trim_is_relative_to_video_or_replacement_before_varispeed() {
        let mut req = request();
        req.start = 100_000;
        req.end = 2_100_000;
        req.rate = 0.5;
        let chain = filter(&req, 3_000_000, 130).unwrap();
        assert!(chain.starts_with("asetpts=PTS-(2970000)/1000000/TB,atrim=start=0:end=2000000us"));
        assert!(chain.contains(
            "asetrate=24000,aresample=48000,apad=whole_len=192000,atrim=end_sample=192000"
        ));
        assert!(
            filter(&req, 0, 130)
                .unwrap()
                .starts_with("asetpts=PTS-(-30000)")
        );
        req.rate = 1.5;
        let chain = filter(&req, 0, -60).unwrap();
        assert!(chain.starts_with("asetpts=PTS-(160000)"));
        assert!(chain.contains("asetrate=72000,aresample=48000,apad=whole_len=64000"));
        assert!(filter(&req, i64::MAX, 0).is_err());
        assert!(filter(&req, 0, i32::MIN).is_err());
    }

    #[test]
    fn container_audio_policy_preserves_each_row_and_only_system_mp4_primes() {
        let source = json!({"streams":[{"index":7,"codec_type":"audio","codec_name":"flac",
            "channels":1,"channel_layout":"mono","tags":{"language":"fra"}}]});
        let mut req = request();
        req.rate = 2.0;
        req.start = 500_000;
        req.end = 2_500_000;
        req.audio = vec![row(Audio::Embedded(7), -100, 128)];
        for (container, codec, encoder) in [
            (Container::Mp4, "aac", AAC_ENCODER),
            (Container::Mkv, "opus", "libopus"),
            (Container::Webm, "opus", "libopus"),
        ] {
            req.container = container;
            let mut cmd = Command::new("ffmpeg");
            let prepared =
                prepare_with(&mut cmd, &req, &source, &mut 1, |_| unreachable!()).unwrap();
            assert_eq!(prepared[0].codec, codec);
            configure(&mut cmd, &req, &prepared).unwrap();
            let args = cmd
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>();
            assert!(args.windows(2).any(|p| p[0] == "-c:a:0" && p[1] == encoder));
            let chain = filter(&req, 0, -100).unwrap();
            assert!(chain.starts_with("asetpts=PTS-(600000)/1000000/TB"));
            assert!(chain.contains("apad=whole_len=48000,atrim=end_sample=48000"));
            assert_eq!(chain.contains("asetpts=N/SR/TB+1024/SR/TB,aresample=48000:async=1:first_pts=0,asetpts=N/SR/TB-1024/SR/TB"),
                crate::audio::export::SYSTEM_AAC && container == Container::Mp4);
        }
    }

    #[test]
    fn replacement_skips_pictures_but_never_guesses_between_audio_tracks() {
        let mut input = json!({"streams":[
            {"index":0,"codec_type":"video"},{"index":4,"codec_type":"audio"}
        ]});
        assert_eq!(replacement_index(&input).unwrap(), 4);
        input["streams"][0]["codec_type"] = json!("audio");
        assert!(replacement_index(&input).is_err());
        assert!(replacement_index(&json!({"streams":[]})).is_err());
    }

    #[test]
    fn independent_audio_inputs_precede_maps_and_keep_output_order() {
        let dir = crate::files::test_dir();
        let a = dir.join("a.wav");
        let b = dir.join("b.wav");
        std::fs::write(&a, b"synthetic A").unwrap();
        std::fs::write(&b, b"synthetic B").unwrap();
        let mut req = request();
        req.audio = vec![
            row(Audio::Embedded(7), 130, 128),
            row(
                Audio::External(super::super::Input::read(a.clone()).unwrap()),
                -60,
                96,
            ),
            row(
                Audio::External(super::super::Input::read(b.clone()).unwrap()),
                50,
                160,
            ),
        ];
        req.origin = 3_000_000;
        let source = json!({"streams":[{"index":7,"codec_type":"audio","codec_name":"aac",
            "channels":2,"tags":{"language":"FRA"},"disposition":{"forced":1}}]});
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-i", "video.mkv", "-i", "sub1.srt", "-i", "sub2.srt"]);
        let mut next_input = 3;
        let prepared = prepare_with(&mut cmd, &req, &source, &mut next_input, |file| {
            let (index, start) = if file.path == a { (4, -10) } else { (8, 20) };
            Ok(
                json!({"streams":[{"index":index,"codec_type":"audio","codec_name":"pcm_s16le",
              "time_base":"1/1000","start_pts":start,"channels":1,
              "tags":{"language":"eng"},"disposition":{"default":1}}]}),
            )
        })
        .unwrap();
        assert_eq!(next_input, 5);
        assert_eq!(
            prepared
                .iter()
                .map(|p| (p.input_index, p.stream_index, p.output_ordinal))
                .collect::<Vec<_>>(),
            [(0, 7, 0), (3, 4, 1), (4, 8, 2)]
        );
        assert_eq!(
            prepared.iter().map(|p| p.origin).collect::<Vec<_>>(),
            [3_000_000, -10_000, 20_000]
        );
        assert_eq!(prepared[0].language.as_deref(), Some("fra"));
        assert!(prepared[0].forced);
        assert!(prepared[1].default);
        assert_eq!(prepared[2].channels, 1);
        assert!(!cmd.get_args().any(|arg| arg == "-map"));
        cmd.args(["-map", "0:3"]);
        configure(&mut cmd, &req, &prepared).unwrap();
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let value = |key: &str| {
            args.iter()
                .position(|v| v == key)
                .map(|p| args[p + 1].as_str())
        };
        let maps = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect::<Vec<_>>();
        assert_eq!(maps, ["0:3", "0:7", "3:4", "4:8"]);
        let first_map = args.iter().position(|v| v == "-map").unwrap();
        assert!(
            args.iter()
                .enumerate()
                .filter(|(_, v)| *v == "-i")
                .all(|(p, _)| p < first_map)
        );
        assert_eq!(value("-b:a:0"), Some("128k"));
        assert_eq!(value("-b:a:1"), Some("96k"));
        assert_eq!(value("-b:a:2"), Some("160k"));
        assert_eq!(value("-disposition:a:0"), Some("forced"));
        assert_eq!(value("-metadata:s:a:0"), Some("language=fra"));
        assert!(
            value("-filter:a:0")
                .unwrap()
                .starts_with("asetpts=PTS-(2870000)")
        );
        assert!(
            value("-filter:a:1")
                .unwrap()
                .starts_with("asetpts=PTS-(50000)")
        );
        assert!(
            value("-filter:a:2")
                .unwrap()
                .starts_with("asetpts=PTS-(-30000)")
        );
        for ordinal in 0..3 {
            assert!(value(&format!("-filter:a:{ordinal}")).is_some());
            assert_eq!(value(&format!("-c:a:{ordinal}")), Some(AAC_ENCODER));
        }
        assert!(
            !args
                .iter()
                .any(|v| matches!(v.as_str(), "-af" | "-c:a" | "-b:a" | "-ac"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn omitted_audio_and_invalid_source_or_layout_fail_closed() {
        let mut req = request();
        let tools = Tools {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
        };
        let mut cmd = Command::new("ffmpeg");
        let mut source =
            json!({"streams":[{"index":7,"codec_type":"audio","codec_name":"aac","channels":2}]});
        let mut next = 1;
        let prepared = prepare(
            &mut cmd,
            &tools,
            &req,
            &source,
            &Control::default(),
            &mut next,
        )
        .unwrap();
        configure(&mut cmd, &req, &prepared).unwrap();
        assert_eq!(
            cmd.get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["-an"]
        );
        req.audio = vec![row(Audio::Embedded(7), 0, 128)];
        source["streams"][0]["channels"] = json!(6);
        assert!(
            prepare(
                &mut cmd,
                &tools,
                &req,
                &source,
                &Control::default(),
                &mut next
            )
            .is_err()
        );
        source["streams"][0]["channels"] = json!(2);
        source["streams"][0]["codec_type"] = json!("subtitle");
        assert!(
            prepare(
                &mut cmd,
                &tools,
                &req,
                &source,
                &Control::default(),
                &mut next
            )
            .is_err()
        );
    }

    #[test]
    fn audio_language_is_normalized_or_rejected_without_silent_loss() {
        let mut req = request();
        req.audio = vec![row(Audio::Embedded(7), 0, 128)];
        let mut source =
            json!({"streams":[{"index":7,"codec_type":"audio","codec_name":"flac","channels":2}]});
        for (code, expected) in [
            (None, None),
            (Some(""), None),
            (Some("UND"), None),
            (Some("FRA"), Some("fra")),
        ] {
            if let Some(code) = code {
                source["streams"][0]["tags"] = json!({"language":code});
            } else {
                source["streams"][0].as_object_mut().unwrap().remove("tags");
            }
            let mut cmd = Command::new("ffmpeg");
            let mut next = 1;
            let prepared =
                prepare_with(&mut cmd, &req, &source, &mut next, |_| unreachable!()).unwrap();
            assert_eq!(prepared[0].language.as_deref(), expected);
        }
        for code in [
            json!("en-US"),
            json!("en"),
            json!("12a"),
            json!(" und "),
            json!(42),
            json!(null),
        ] {
            source["streams"][0]["tags"] = json!({"language":code});
            let mut cmd = Command::new("ffmpeg");
            let mut next = 1;
            assert!(prepare_with(&mut cmd, &req, &source, &mut next, |_| unreachable!()).is_err());
        }
    }

    #[test]
    fn webm_prepares_opus_without_losing_mono_or_unspecified_metadata() {
        let mut req = request();
        req.container = Container::Webm;
        req.audio = vec![row(Audio::Embedded(7), 0, 100)];
        let source = json!({"streams":[{"index":7,"codec_type":"audio","codec_name":"flac",
            "channels":1,"channel_layout":"mono","tags":{"language":"UND"}}]});
        let mut cmd = Command::new("ffmpeg");
        let mut next = 1;
        let prepared =
            prepare_with(&mut cmd, &req, &source, &mut next, |_| unreachable!()).unwrap();
        assert_eq!(prepared[0].codec, "opus");
        assert_eq!(prepared[0].channels, 1);
        assert!(prepared[0].language.is_none());
        configure(&mut cmd, &req, &prepared).unwrap();
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|p| p[0] == "-c:a:0" && p[1] == "libopus")
        );
        assert!(
            args.windows(2)
                .any(|p| p[0] == "-metadata:s:a:0" && p[1] == "language=und")
        );
        assert!(!args.iter().any(|a| a == "-ac"));
    }

    #[test]
    fn external_source_change_during_probe_does_not_prepare() {
        let dir = crate::files::test_dir();
        let path = dir.join("replacement.wav");
        std::fs::write(&path, b"source").unwrap();
        let mut req = request();
        req.audio = vec![row(
            Audio::External(super::super::Input::read(path.clone()).unwrap()),
            0,
            128,
        )];
        let mut cmd = Command::new("ffmpeg");
        let source = json!({"streams":[]});
        let mut next = 1;
        assert!(
            prepare_with(&mut cmd, &req, &source, &mut next, |_| {
                std::fs::write(&path, b"source changed").unwrap();
                Ok(
                    json!({"streams":[{"index":1,"codec_type":"audio","codec_name":"pcm_s16le",
              "channels":2,"time_base":"1/1000"}]}),
                )
            })
            .is_err()
        );
        assert_eq!(next, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
