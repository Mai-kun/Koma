//! Quick export never falls back to encoding. Partial copies require proven
//! AVC random access and no reordered pictures or interleaved track cuts.
use super::{
    Audio, ColorMode, Container, Control, Request, Sub, SubtitleMode, Tools, probe, process,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::process::Command;
use std::time::Duration;

impl Container {
    pub fn video_copy(self, codec: &str) -> bool {
        match self {
            Self::Mp4 => matches!(codec, "h264" | "hevc" | "av1"),
            Self::Mkv => matches!(codec, "h264" | "hevc" | "av1" | "vp9" | "ffv1"),
            Self::Webm => matches!(codec, "vp9" | "av1"),
        }
    }
    pub fn audio_copy(self, codec: &str) -> bool {
        match self {
            Self::Mp4 => codec == "aac",
            Self::Mkv => matches!(codec, "aac" | "opus" | "vorbis" | "flac" | "mp3"),
            Self::Webm => matches!(codec, "opus" | "vorbis"),
        }
    }
    pub fn sub_copy(self, codec: &str) -> bool {
        matches!(
            (self, codec),
            (Self::Mkv, "subrip") | (Self::Mp4, "mov_text")
        )
    }
}
pub(super) fn verify_side_data(input: &Value, output: &Value) -> Result<()> {
    for tag in [
        "Display Matrix",
        "Mastering display metadata",
        "Content light level metadata",
        "DOVI configuration record",
    ] {
        let side = |v: &Value| {
            v["side_data_list"]
                .as_array()
                .and_then(|list| list.iter().find(|row| row["side_data_type"] == tag))
                .cloned()
        };
        ensure!(
            side(input) == side(output),
            "Контейнер изменил метаданные {tag}"
        );
    }
    Ok(())
}
pub(super) fn eligible(req: &Request) -> Result<()> {
    // Zoom and pan describe the viewport, never the output.
    let mut edits = req.edits.clone();
    edits.view = Default::default();
    ensure!(
        edits.is_neutral()
            && req.rate == 1.0
            && req.color_mode == ColorMode::Sdr
            && req.audio.iter().all(|row| row.offset_ms == 0)
            && req
                .subtitles
                .iter()
                .all(|row| row.offset_ms == 0 && row.mode == SubtitleMode::Soft),
        "Для правок, скорости, сдвига или наложения субтитров нужно перекодирование"
    );
    ensure!(
        req.audio.len() <= 1
            && req.subtitles.len() <= 1
            && req
                .audio
                .iter()
                .all(|row| matches!(row.source, Audio::Embedded(_)))
            && req
                .subtitles
                .iter()
                .all(|row| matches!(row.source, Sub::Embedded(_))),
        "Быстрое копирование поддерживает не более одной встроенной дорожки каждого типа. Выберите перекодирование."
    );
    ensure!(
        !req.chapters || (req.whole() && req.origin == 0 && req.container == Container::Mkv),
        "Главы можно копировать только в MKV целиком с началом в нуле"
    );
    ensure!(
        req.whole() || (req.origin == 0 && req.audio.is_empty() && req.subtitles.is_empty()),
        "Для обрезки с аудио или субтитрами нужно перекодирование"
    );
    Ok(())
}

pub(super) fn configure(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    source: &Value,
    ctl: &Control,
) -> Result<()> {
    eligible(req)?;
    let format = &source["format"];
    let mov = format["format_name"]
        .as_str()
        .is_some_and(|s| s.starts_with("mov,"));
    ensure!(
        mov || format["format_name"] == "matroska,webm",
        "Копирование доступно для MP4, MOV, MKV и WebM"
    );
    let video = probe::stream(source, req.video, "video")?;
    let codec = video["codec_name"].as_str().unwrap_or_default();
    ensure!(
        req.container.video_copy(codec),
        "Видеокодек {codec} нельзя скопировать в {}",
        req.container.extension()
    );
    ensure!(
        req.container == Container::Mp4
            || !video["side_data_list"].as_array().is_some_and(|list| list
                .iter()
                .any(|side| side["side_data_type"] == "Display Matrix")),
        "Для сохранения поворота выберите MP4 или перекодирование"
    );
    if req.chapters || !req.whole() {
        ensure!(
            zero_origin(format),
            "FFprobe не подтвердил нулевое начало контейнера. Проверьте версию инструментов или выберите перекодирование"
        );
    }
    if !req.whole() {
        ensure!(
            mov && codec == "h264"
                && video["codec_tag_string"] == "avc1"
                && video["nal_length_size"] == "4"
                && video["has_b_frames"] == 0
                && video["start_pts"] == 0,
            "Быстрая обрезка доступна для H.264 (avc1) без B-кадров в MP4. Выберите перекодирование"
        );
        check_idr(tools, req, video, req.start, ctl)?;
        if !exact_time(video, &video["duration_ts"], req.end) {
            check_idr(tools, req, video, req.end, ctl)?;
        }
        cmd.arg("-ss").arg(format!("{}us", req.start));
    }
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        probe::FORMATS,
        "-i",
    ])
    .arg(&req.source.path);
    let mut output_index = 0;
    let mut map = |index: usize, track: &Value| {
        let flags = &track["disposition"];
        let disposition = match (flags["default"] == 1, flags["forced"] == 1) {
            (true, true) => "default+forced",
            (true, false) => "default",
            (false, true) => "forced",
            _ => "0",
        };
        cmd.arg("-map")
            .arg(format!("0:{index}"))
            .arg(format!("-disposition:{output_index}"))
            .arg(disposition);
        output_index += 1;
    };
    map(req.video, video);
    if let Some(super::AudioTrack {
        source: Audio::Embedded(index),
        ..
    }) = req.audio.first()
    {
        let track = probe::stream(source, *index, "audio")?;
        super::normalized_language(track)?;
        let codec = track["codec_name"].as_str().unwrap_or_default();
        ensure!(
            req.container.audio_copy(codec),
            "Нельзя скопировать звук {codec} в выбранный контейнер"
        );
        map(*index, track);
    }
    if let Some(super::SubtitleTrack {
        source: Sub::Embedded(index),
        ..
    }) = req.subtitles.first()
    {
        let track = probe::stream(source, *index, "subtitle")?;
        super::normalized_language(track)?;
        ensure!(
            req.container
                .sub_copy(track["codec_name"].as_str().unwrap_or_default()),
            "Для копирования подходят SubRip в MKV или MOV text в MP4"
        );
        map(*index, track);
    }
    // A generic -map_metadata -1 also drops stream languages and chapter titles.
    cmd.args([
        "-map_metadata:g",
        "-1:g",
        "-map_chapters",
        if req.chapters { "0" } else { "-1" },
        "-c",
        "copy",
    ]);
    if !req.whole() {
        cmd.arg("-t").arg(format!("{}us", req.end - req.start));
    }
    Ok(())
}

// Check exact alignment without converting a frame number via guessed FPS.
fn exact_time(video: &Value, ticks: &Value, us: i64) -> bool {
    let Some((num, den)) = video["time_base"].as_str().and_then(|s| s.split_once('/')) else {
        return false;
    };
    let (Ok(n), Ok(d), Some(t)) = (num.parse::<i32>(), den.parse::<i32>(), ticks.as_i64()) else {
        return false;
    };
    n > 0 && d > 0 && i128::from(t) * i128::from(n) * 1_000_000 == i128::from(us) * i128::from(d)
}

fn check_idr(tools: &Tools, req: &Request, video: &Value, us: i64, ctl: &Control) -> Result<()> {
    let mut cmd = tools.ffprobe();
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        probe::FORMATS,
        "-select_streams",
    ])
    .arg(req.video.to_string())
    .arg("-read_intervals")
    .arg(format!("{us}us%+#1"))
    .args([
        "-show_entries",
        "packet=pts,dts,size,pos,flags",
        "-of",
        "json",
        "-i",
    ])
    .arg(&req.source.path);
    let data: Value = serde_json::from_slice(&process::capture(
        &mut cmd,
        ctl,
        8192,
        Duration::from_secs(30),
    )?)?;
    let p = &data["packets"][0];
    ensure!(
        exact_time(video, &p["pts"], us)
            && p["pts"] == p["dts"]
            && p["flags"]
                .as_str()
                .is_some_and(|flags| flags.trim_end_matches('_') == "K"),
        "Граница {us} мкс не совпадает с опорным кадром. Выберите перекодирование"
    );
    let size = p["size"]
        .as_str()
        .context("Нет размера пакета")?
        .parse::<usize>()?;
    let pos = p["pos"]
        .as_str()
        .context("Нет позиции пакета")?
        .parse::<u64>()?;
    ensure!(
        (5..=8 * 1024 * 1024).contains(&size),
        "Недопустимый размер пакета"
    );
    let mut f = File::open(&req.source.path)?;
    f.seek(SeekFrom::Start(pos))?;
    let mut packet = vec![0; size];
    f.read_exact(&mut packet)?;
    ensure!(
        idr(&packet),
        "Граница {us} мкс не является IDR. Выберите перекодирование"
    );
    Ok(())
}

// AVC1 stores each NAL with a length prefix. A key flag alone can mean a
// recovery point in an open GOP. Require reference IDR slices and no other VCL.
fn idr(mut bytes: &[u8]) -> bool {
    let mut found = false;
    while !bytes.is_empty() {
        let Some((len, rest)) = bytes.split_first_chunk::<4>() else {
            return false;
        };
        let Some((nal, tail)) = rest.split_at_checked(u32::from_be_bytes(*len) as usize) else {
            return false;
        };
        if nal.len() < 2 || nal[0] & 0x80 != 0 {
            return false;
        }
        match nal[0] & 31 {
            5 if nal[0] & 0x60 != 0 => found = true,
            6..=12 => {}
            _ => return false,
        }
        bytes = tail;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idr_rejects_recovery_points_and_bad_lengths() {
        let mut sample = vec![0, 0, 0, 2, 9, 16, 0, 0, 0, 2, 0x65, 1];
        assert!(idr(&sample));
        sample[10] = 0x61;
        assert!(!idr(&sample));
        sample[10] = 0x65;
        sample.extend([0, 0, 0, 2, 0x61, 0]);
        assert!(!idr(&sample));
        assert!(!idr(&sample[..11]));
        assert!(!idr(&[255; 8]));
    }

    #[test]
    fn lost_side_data_is_rejected() {
        let src = json!({"side_data_list":[{"side_data_type":"Display Matrix","rotation":90}]});
        verify_side_data(&src, &src).unwrap();
        assert!(verify_side_data(&src, &Value::Null).is_err());
    }
    #[test]
    fn fractional_boundary_requires_exact_match() {
        let stream = json!({"time_base":"1/90000"});
        assert!(exact_time(&stream, &json!(9000), 100000));
        assert!(!exact_time(&stream, &json!(3003), 33367));
        assert!(!exact_time(&stream, &json!(i64::MAX), 0));
    }

    #[test]
    fn reject_multi_track_and_hdr_copy_without_reducing_selection() {
        use super::super::{AudioTrack, SubtitleTrack, test_request};
        let mut r = test_request(&std::env::current_exe().unwrap());
        r.audio = [2, 1]
            .into_iter()
            .map(|i| AudioTrack {
                source: Audio::Embedded(i),
                offset_ms: 0,
                kbps: 128,
            })
            .collect();
        assert!(eligible(&r).is_err());
        assert_eq!(r.audio.len(), 2);
        r.audio.truncate(1);
        r.subtitles = [4, 3]
            .into_iter()
            .map(|i| SubtitleTrack {
                source: Sub::Embedded(i),
                offset_ms: 0,
                mode: SubtitleMode::Soft,
            })
            .collect();
        assert!(eligible(&r).is_err());
        assert_eq!(r.subtitles.len(), 2);
        r.subtitles.truncate(1);
        eligible(&r).unwrap();
        r.subtitles[0].mode = SubtitleMode::Burn;
        assert!(eligible(&r).is_err());
        r.subtitles[0].mode = SubtitleMode::Soft;
        r.audio[0].offset_ms = 1;
        assert!(eligible(&r).is_err());
        r.audio[0].offset_ms = 0;
        r.color_mode = ColorMode::PreserveHdr10;
        assert!(eligible(&r).is_err());
    }
    #[test]
    fn never_drop_an_edit_or_trim_audio_by_packet() {
        let mut r = super::super::test_request(&std::env::current_exe().unwrap());
        r.audio = vec![super::super::AudioTrack {
            source: Audio::Embedded(2),
            offset_ms: 0,
            kbps: 128,
        }];
        eligible(&r).unwrap();
        r.start = 500_000;
        assert!(eligible(&r).is_err());
        r.audio.clear();
        eligible(&r).unwrap();
        r.edits.flip_v = true;
        assert!(eligible(&r).is_err());
    }
}

fn zero_origin(format: &Value) -> bool {
    format["start_time"] == "0.000000"
}

#[test]
fn incompatible_probe_origin_stays_ineligible() {
    use serde_json::json;
    assert!(zero_origin(&json!({"start_time":"0.000000"})));
    assert!(!zero_origin(&json!({"start_time":"-0.021000"})));
    assert!(!zero_origin(&json!({})));
}
