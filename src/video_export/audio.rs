//! Advanced export uses a single explicitly mapped audio track. The live
//! playback mixer, EQ, device and delay have no role in this timeline.
use super::{Audio, Container, Control, Request, Sub, Tools, probe};
use crate::audio::export::{AAC_ENCODER, check_aac};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::process::Command;

fn replacement_index(data: &Value) -> Result<usize> {
    let mut tracks = data["streams"]
        .as_array()
        .context("Нет списка дорожек")?
        .iter()
        .filter(|s| s["codec_type"] == "audio");
    let first = tracks.next().context("В файле замены нет аудио")?;
    ensure!(
        tracks.next().is_none(),
        "В файле замены должна быть одна аудиодорожка"
    );
    first["index"]
        .as_u64()
        .and_then(|i| usize::try_from(i).ok())
        .context("Не удалось определить номер аудиодорожки")
}

fn filter(req: &Request, origin: i64) -> Result<String> {
    ensure!(
        req.audio_ms.unsigned_abs() <= 60_000 && [0.5, 1.0, 1.5, 2.0].contains(&req.rate),
        "Недопустимая скорость или сдвиг звука"
    );
    // -copyts retains the shared video clock. For a replacement, align its
    // own stream origin to video zero. Positive offset delays before scaling.
    let shift = origin
        .checked_add(req.start)
        .and_then(|time| time.checked_sub(i64::from(req.audio_ms) * 1000))
        .context("Сдвиг звука за пределами шкалы времени")?;
    let duration = req
        .end
        .checked_sub(req.start)
        .context("Неверная длительность")?;
    // Varispeed changes pitch. Round once to a whole output sample at 48 kHz.
    let speed_hz = (48_000.0 * req.rate) as i64;
    let numerator = i128::from(duration) * 48_000 * 48_000;
    let denominator = i128::from(speed_hz) * 1_000_000;
    let count = (numerator + denominator / 2) / denominator;
    ensure!(count > 0, "Интервал короче одного аудиосэмпла");
    let mut chain = format!(
        "asetpts=PTS-({shift})/1000000/TB,atrim=start=0:end={duration}us,aresample=48000:async=1:first_pts=0"
    );
    if speed_hz != 48_000 {
        chain.push_str(&format!(",asetrate={speed_hz},aresample=48000"));
    }
    // apad emits small blocks even when the audio ends before the selection.
    Ok(format!(
        "{chain},apad=whole_len={count},atrim=end_sample={count},asetpts=N/SR/TB"
    ))
}

pub(super) fn configure(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    source: &Value,
    ctl: &Control,
) -> Result<()> {
    let external;
    let (input, index, audio, origin) = match &req.audio {
        Audio::None => {
            cmd.arg("-map").arg(format!("0:{}", req.video)).arg("-an");
            return Ok(());
        }
        Audio::Embedded(index) => (
            0,
            *index,
            probe::stream(source, *index, "audio")?,
            req.origin,
        ),
        Audio::External(file) => {
            file.verify()?;
            external = probe::inspect(tools, &file.path, ctl)?;
            let index = replacement_index(&external)?;
            let audio = probe::stream(&external, index, "audio")?;
            file.verify()?;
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
            // A prepared soft subtitle file, if present, follows input zero.
            let soft = !req.burn && !matches!(req.sub, Sub::None);
            (1 + usize::from(soft), index, audio, probe::origin(audio)?)
        }
    };
    ensure!(
        matches!(audio["channels"].as_u64(), Some(1 | 2)),
        "Поддерживается только моно или стерео. Выберите другую дорожку или отключите звук."
    );
    ensure!(
        (64..=256).contains(&req.audio_kbps),
        "Задайте битрейт звука от 64 до 256 кбит/с"
    );
    let codec = if req.container == Container::Webm {
        "libopus"
    } else {
        check_aac(
            48_000,
            audio["channels"].as_u64().unwrap_or_default(),
            req.audio_kbps,
        )?;
        AAC_ENCODER
    };
    let flags = &audio["disposition"];
    let disposition = match (flags["default"] == 1, flags["forced"] == 1) {
        (true, true) => "default+forced",
        (true, false) => "default",
        (false, true) => "forced",
        _ => "0",
    };
    cmd.arg("-map")
        .arg(format!("0:{}", req.video))
        .arg("-map")
        .arg(format!("{input}:{index}"))
        .arg("-af")
        .arg(filter(req, origin)?)
        .args(["-c:a", codec, "-threads:a", "1", "-b:a"])
        .arg(format!("{}k", req.audio_kbps))
        .args(["-disposition:a:0", disposition]);
    if let Some(language) = audio["tags"]["language"].as_str()
        && language.len() == 3
        && language.bytes().all(|c| c.is_ascii_alphabetic())
    {
        cmd.arg("-metadata:s:a:0")
            .arg(format!("language={language}"));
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
        req.audio_kbps = 128;
        req
    }

    #[test]
    fn audio_trim_is_relative_to_video_or_replacement_before_varispeed() {
        let mut req = request();
        req.start = 100_000;
        req.end = 2_100_000;
        req.audio_ms = 130;
        req.rate = 0.5;
        let chain = filter(&req, 3_000_000).unwrap();
        assert!(chain.starts_with("asetpts=PTS-(2970000)/1000000/TB,atrim=start=0:end=2000000us"));
        assert!(chain.contains(
            "asetrate=24000,aresample=48000,apad=whole_len=192000,atrim=end_sample=192000"
        ));
        assert!(filter(&req, 0).unwrap().starts_with("asetpts=PTS-(-30000)"));
        req.audio_ms = -60;
        req.rate = 1.5;
        let chain = filter(&req, 0).unwrap();
        assert!(chain.starts_with("asetpts=PTS-(160000)"));
        assert!(chain.contains("asetrate=72000,aresample=48000,apad=whole_len=64000"));
        assert!(filter(&req, i64::MAX).is_err());
        req.audio_ms = i32::MIN;
        assert!(filter(&req, 0).is_err());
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
    fn mapping_uses_absolute_indices_and_rejects_unrequested_downmix() {
        let mut req = request();
        let tools = Tools {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
        };
        let mut source = json!({"streams":[
            {"index":7,"codec_type":"audio","codec_name":"aac","channels":2,
             "tags":{"language":"fra"},"disposition":{"forced":1}}
        ]});
        let args = |req: &Request, source: &Value| -> Result<Vec<String>> {
            let mut cmd = Command::new("ffmpeg");
            configure(&mut cmd, &tools, req, source, &Control::default())?;
            Ok(cmd
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect())
        };
        assert_eq!(args(&req, &source).unwrap(), ["-map", "0:3", "-an"]);
        req.audio = Audio::Embedded(7);
        let mapped = args(&req, &source).unwrap();
        assert_eq!(&mapped[..4], ["-map", "0:3", "-map", "0:7"]);
        for value in [AAC_ENCODER, "128k", "language=fra", "forced"] {
            assert!(mapped.iter().any(|arg| arg == value));
        }
        req.container = Container::Webm;
        assert!(
            args(&req, &source)
                .unwrap()
                .iter()
                .any(|arg| arg == "libopus")
        );
        source["streams"][0]["channels"] = json!(6);
        assert!(args(&req, &source).is_err());
    }
}
