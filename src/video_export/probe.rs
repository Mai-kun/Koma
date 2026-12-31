//! Validate the stream identities from playback against a fresh local demux.
use super::{Audio, Control, Request, Sub, Tools, process};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{path::Path, time::Duration};

// Keep playlist, concat and image sequence demuxers out even for local files.
pub(super) const FORMATS: &str = "mov,matroska,webm,avi,mpegts,mpeg,flv,flac,wav,srt,aac,mp3,ogg";

pub(super) fn inspect(tools: &Tools, path: &Path, ctl: &Control) -> Result<Value> {
    ensure!(
        path.is_absolute(),
        "Нужен абсолютный путь к локальному файлу"
    );
    let mut cmd = tools.ffprobe();
    cmd.args(["-protocol_whitelist", "file", "-format_whitelist", FORMATS])
        .args([
            "-show_streams",
            "-show_format",
            "-show_chapters",
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
    let bytes = process::capture(&mut cmd, ctl, 2 * 1024 * 1024, Duration::from_secs(30))?;
    let data: Value =
        serde_json::from_slice(&bytes).context("Не удалось прочитать ответ ffprobe")?;
    ensure!(
        data["streams"].as_array().is_some_and(|s| !s.is_empty()) && data["format"].is_object(),
        "ffprobe не нашёл дорожек или контейнера"
    );
    Ok(data)
}

// System AAC needs an explicit MP4 edit-list skip for every audio row. A
// successful encoder exit alone cannot establish that the preroll is hidden.
fn validate_aac_preroll(stream: &Value, packets: &Value, expected_samples: i64) -> Result<()> {
    let delay = super::audio::AAC_PREROLL;
    ensure!(
        expected_samples > 0
            && stream["time_base"] == "1/48000"
            && stream["start_pts"] == 0
            && stream["duration_ts"]
                .as_i64()
                .is_some_and(|n| n.abs_diff(expected_samples) <= delay as u64),
        "MP4 не сохранил начало или длительность аудиодорожки"
    );
    let rows = packets["packets"]
        .as_array()
        .context("Не найден первый пакет AAC")?;
    ensure!(rows.len() == 1, "Не найден первый пакет AAC");
    let first = &rows[0];
    ensure!(
        first["stream_index"] == stream["index"]
            && first["codec_type"] == "audio"
            && first["pts"].as_i64() == Some(-delay)
            && first["duration"].as_i64().is_some_and(|n| n >= delay)
            && first["side_data_list"].as_array().is_some_and(|side| side
                .iter()
                .any(|entry| entry["side_data_type"] == "Skip Samples"
                    && entry["skip_samples"].as_i64() == Some(delay))),
        "MP4 не сохранил компенсацию начальной задержки AAC; файл не опубликован"
    );
    Ok(())
}

pub(super) fn verify_aac_preroll(
    tools: &Tools,
    path: &Path,
    ordinal: usize,
    stream: &Value,
    expected_samples: i64,
    ctl: &Control,
) -> Result<()> {
    let mut cmd = tools.ffprobe();
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov",
        "-select_streams",
    ])
    .arg(format!("a:{ordinal}"))
    .args([
        "-read_intervals",
        "%+#1",
        "-show_packets",
        "-of",
        "json",
        "-i",
    ])
    .arg(path);
    let bytes = process::capture(&mut cmd, ctl, 64 * 1024, Duration::from_secs(10))?;
    validate_aac_preroll(stream, &serde_json::from_slice(&bytes)?, expected_samples)
}

pub(super) fn stream<'a>(probe: &'a Value, index: usize, kind: &str) -> Result<&'a Value> {
    let mut found = probe["streams"]
        .as_array()
        .context("Отсутствует список дорожек")?
        .iter()
        .filter(|s| s["index"].as_u64() == Some(index as u64));
    let s = found
        .next()
        .with_context(|| format!("Нет дорожки №{index}"))?;
    ensure!(
        found.next().is_none() && s["codec_type"] == kind && s["codec_name"].is_string(),
        "Не удалось подтвердить дорожку №{index} ({kind})"
    );
    if kind == "video" {
        let flags = &s["disposition"];
        ensure!(
            flags["attached_pic"] == 0 && flags["timed_thumbnails"] != 1,
            "Нельзя экспортировать обложку или миниатюры как видео"
        );
    }
    Ok(s)
}

// Match demux_thread's av_rescale_q to AV_TIME_BASE_Q (nearest, ties away
// from zero). i64 ticks × positive i32 numerator × 10^6 fits i128.
pub(super) fn origin(stream: &Value) -> Result<i64> {
    let (num, den) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("Нет шкалы времени дорожки")?;
    let (num, den) = (num.parse::<i32>()?, den.parse::<i32>()?);
    ensure!(num > 0 && den > 0, "Некорректная шкала времени дорожки");
    let Some(pts) = stream.get("start_pts") else {
        return Ok(0);
    };
    let ticks = pts.as_i64().context("Некорректное начало дорожки")?;
    let us = i128::from(ticks) * i128::from(num) * 1_000_000;
    let den = i128::from(den);
    i64::try_from((us + us.signum() * (den / 2)) / den).context("Время вне допустимого диапазона")
}

pub(super) fn validate(req: &Request, probe: &Value) -> Result<()> {
    let video = stream(probe, req.video, "video")?;
    ensure!(
        origin(video)? == req.origin,
        "Начало видеодорожки изменилось. Откройте файл заново"
    );
    for row in &req.audio {
        if let Audio::Embedded(index) = &row.source {
            let sound = stream(probe, *index, "audio")?;
            if req.encoding.is_some() {
                ensure!(
                    matches!(sound["channels"].as_u64(), Some(1 | 2)),
                    "Для перекодирования нужны моно или стерео"
                );
            }
        }
    }
    for row in &req.subtitles {
        if let Sub::Embedded(index) = &row.source {
            let sub = stream(probe, *index, "subtitle")?;
            if req.encoding.is_some() {
                ensure!(
                    sub["codec_name"] == "subrip",
                    "Для перекодирования нужны субтитры SubRip"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aac_preroll_requires_exact_leading_skip_and_bounded_stream_timing() {
        let stream =
            json!({"index": 2, "time_base": "1/48000", "start_pts": 0, "duration_ts": 48128});
        let packets = json!({"packets": [{"codec_type":"audio", "stream_index":2,
            "pts":-1024, "duration":1024, "side_data_list":[{"side_data_type":"Skip Samples", "skip_samples":1024}]}]});
        validate_aac_preroll(&stream, &packets, 48_000).unwrap();
        for (key, bad) in [
            ("pts", json!(0)),
            ("duration", json!(512)),
            ("stream_index", json!(1)),
            ("side_data_list", json!([])),
            (
                "side_data_list",
                json!([{"side_data_type":"Skip Samples","skip_samples":512}]),
            ),
        ] {
            let mut changed = packets.clone();
            changed["packets"][0][key] = bad;
            assert!(validate_aac_preroll(&stream, &changed, 48_000).is_err());
        }
        for (key, bad) in [
            ("start_pts", json!(1024)),
            ("duration_ts", json!(49025)),
            ("duration_ts", json!(null)),
            ("time_base", json!("1/1000")),
        ] {
            let mut changed = stream.clone();
            changed[key] = bad;
            assert!(validate_aac_preroll(&changed, &packets, 48_000).is_err());
        }
    }

    #[test]
    fn absolute_indices_exclude_cover_duplicates_and_type_changes() {
        let input = json!({"streams": [
            {"index": 1, "codec_type": "video", "codec_name": "png", "disposition": {"attached_pic": 1}},
            {"index": 4, "codec_type": "video", "codec_name": "h264", "disposition": {"attached_pic": 0}},
            {"index": 5, "codec_type": "audio", "codec_name": "aac"},
            {"index": 5, "codec_type": "audio", "codec_name": "aac"},
            {"index": 7, "codec_type": "subtitle", "codec_name": "subrip", "disposition": {"forced": 1}}
        ]});
        assert_eq!(stream(&input, 4, "video").unwrap()["codec_name"], "h264");
        assert_eq!(
            stream(&input, 7, "subtitle").unwrap()["disposition"]["forced"],
            1
        );
        assert!(stream(&input, 0, "video").is_err());
        assert!(stream(&input, 1, "video").is_err());
        assert!(stream(&input, 4, "audio").is_err());
        assert!(stream(&input, 5, "audio").is_err());
    }

    #[test]
    fn all_requested_absolute_streams_must_still_exist() {
        use super::super::{AudioTrack, SubtitleMode, SubtitleTrack, test_request};
        let mut req = test_request(&std::env::current_exe().unwrap());
        req.video = 4;
        req.audio = [8, 2]
            .into_iter()
            .map(|index| AudioTrack {
                source: Audio::Embedded(index),
                offset_ms: 0,
                kbps: 128,
            })
            .collect();
        req.subtitles = vec![SubtitleTrack {
            source: Sub::Embedded(11),
            offset_ms: 0,
            mode: SubtitleMode::Soft,
        }];
        let mut data = json!({"streams": [
            {"index":4,"codec_type":"video","codec_name":"h264","disposition":{"attached_pic":0},"time_base":"1/1000","start_pts":0},
            {"index":8,"codec_type":"audio","codec_name":"aac","channels":2},
            {"index":2,"codec_type":"audio","codec_name":"aac","channels":1},
            {"index":11,"codec_type":"subtitle","codec_name":"subrip"},
        ]});
        validate(&req, &data).unwrap();
        data["streams"][2]["codec_type"] = json!("video");
        assert!(validate(&req, &data).is_err());
        data["streams"][2]["codec_type"] = json!("audio");
        data["streams"][3]["index"] = json!(12);
        assert!(validate(&req, &data).is_err());
    }

    #[test]
    fn signed_origin_uses_exact_ticks_and_checks_range() {
        let at = |pts: i64, base: &str| origin(&json!({"time_base":base,"start_pts":pts}));
        assert_eq!(at(30720, "1/10240").unwrap(), 3_000_000);
        assert_eq!(at(-1, "1/128").unwrap(), -7813);
        assert_eq!(at(1, "1/128").unwrap(), 7813);
        assert_eq!(origin(&json!({"time_base":"1/1000"})).unwrap(), 0);
        assert!(at(i64::MAX, "1/1").is_err());
        assert!(at(1, "1/0").is_err());
    }
}
