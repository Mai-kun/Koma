//! Decode on the original timeline. Normalize once at the video origin and
//! keep any initial gap between the in point and the first included frame.
use super::{
    ColorMode, Control, Encoding, Request, Tools, audio, color, geometry, grade, probe, subtitle,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::process::Command;

fn rotation(video: &Value) -> Result<f64> {
    let Some(matrix) = video["side_data_list"].as_array().and_then(|list| {
        list.iter()
            .find(|row| row["side_data_type"] == "Display Matrix")
    }) else {
        return Ok(0.0);
    };
    // A scalar angle alone loses reflection, nonuniform scaling and skew.
    let values = matrix["displaymatrix"]
        .as_str()
        .context("Нет матрицы поворота")?
        .lines()
        .filter_map(|s| s.split_once(':'))
        .flat_map(|(_, n)| n.split_whitespace())
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        matches!(values.as_slice(), [a,b,0,c,d,0,_,_,1073741824]
        if a==d && b.checked_neg()==Some(*c) &&
            matches!((a.unsigned_abs(),b.unsigned_abs()), (65536,0)|(0,65536))),
        "Поддерживается только стандартный поворот исходного видео"
    );
    matrix["rotation"]
        .as_f64()
        .context("Не удалось прочитать поворот")
}

fn plan(req: &Request, video: &Value, enc: Encoding) -> Result<(Vec<String>, (u32, u32))> {
    let dim = |key: &str| {
        video[key]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .context("Нет размеров видео")
    };
    let (filters, size) = geometry::plan(
        &req.edits,
        dim("width")?,
        dim("height")?,
        rotation(video)?,
        enc.size,
    )?;
    enc.validate(req.container, size)?;
    Ok((filters, size))
}

/// Own every subtitle scratch file until the final output has been verified
/// and published. Audio plans describe exact output metadata; original inputs
/// remain protected by Request::verify_inputs at each publication boundary.
pub(super) struct Prepared {
    pub(super) audio: Vec<audio::PreparedAudio>,
    pub(super) subtitles: Vec<subtitle::Prepared>,
}

impl Prepared {
    pub(super) fn verify(&self) -> Result<()> {
        for track in &self.subtitles {
            track.verify()?;
        }
        Ok(())
    }
}

pub(super) fn configure(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    source: &Value,
    ctl: &Control,
    enc: Encoding,
) -> Result<Prepared> {
    if req.color_mode == ColorMode::PreserveHdr10 {
        color::preserve_hdr10_unavailable()?;
    }
    req.validate()?;
    ctl.check()?;
    req.verify_inputs()?;
    ensure!(
        !req.chapters,
        "Для перекодирования отключите сохранение глав"
    );
    let video = probe::stream(source, req.video, "video")?;
    let (geometry, _) = plan(req, video, enc)?;
    let grade = grade::filters(req.edits.color)?;
    let start = req
        .origin
        .checked_add(req.start)
        .context("Переполнение начала")?;
    let end = req
        .origin
        .checked_add(req.end)
        .context("Переполнение конца")?;
    let mut chain = vec![
        "settb=AVTB".to_string(),
        format!("trim=start_pts={start}:end_pts={end}"),
        format!("setpts=(PTS-({start}))/{}", req.rate),
    ];
    chain.extend(geometry);
    // Display rotation takes an absolute stream specifier. Explicitly remove
    // the source matrix before baking the same orientation as playback.
    cmd.args(["-copyts", "-noautorotate"])
        .arg(format!("-display_rotation:{}", req.video))
        .args([
            "0",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            probe::FORMATS,
            "-i",
        ])
        .arg(&req.source.path);
    // All external and prepared inputs must be assigned explicit, monotonic
    // indices before any output mappings/options are emitted. Burn stages
    // are not inputs; the sole burn stage supplies only its safe filter.
    let mut next_input = 1;
    let audio = audio::prepare(cmd, tools, req, source, ctl, &mut next_input)?;
    let subtitles = subtitle::prepare(cmd, tools, req, source, ctl, &mut next_input)?;
    let prepared = Prepared { audio, subtitles };
    ctl.check()?;
    req.verify_inputs()?;
    prepared.verify()?;
    // Exactly one video stream, followed by selected audio/soft subtitle rows
    // in the original UI order, independent of input placement.
    cmd.arg("-map").arg(format!("0:{}", req.video));
    audio::configure(cmd, req, &prepared.audio)?;
    if !req.audio.is_empty() && audio::needs_aac_preroll(req.container) {
        cmd.args(["-avoid_negative_ts", "disabled", "-use_editlist", "1"]);
    }
    let mut burn = Vec::new();
    for track in &prepared.subtitles {
        burn.extend(track.configure(cmd));
    }
    cmd.args(["-map_metadata", "-1", "-map_chapters", "-1"]);
    color::configure(cmd, video, &mut chain, grade, burn)?;
    cmd.arg("-vf").arg(chain.join(","));
    enc.configure(cmd);
    Ok(prepared)
}

pub(super) fn verify(req: &Request, video: &Value, output: &Value, enc: Encoding) -> Result<()> {
    if req.color_mode == ColorMode::PreserveHdr10 {
        color::preserve_hdr10_unavailable()?;
    }
    let (_, (w, h)) = plan(req, video, enc)?;
    ensure!(
        output["codec_name"] == enc.encoder.codec()
            && output["width"] == w
            && output["height"] == h
            && rotation(output)? == 0.0,
        "Кодек, размер или поворот результата не соответствует заданию"
    );
    color::verify(video, output)
}

#[cfg(test)]
mod tests {
    use super::super::{
        Audio, AudioTrack, ColorMode, Container, Encoder, Input, Sub, SubtitleMode, SubtitleTrack,
    };
    use super::*;
    use serde_json::json;

    fn profile() -> Encoding {
        Encoding {
            encoder: Encoder::Avc,
            kbps: 700,
            quality: None,
            preset: 1,
            size: None,
        }
    }

    #[test]
    fn transcode_puts_every_input_before_maps_and_preserves_row_order() -> Result<()> {
        let dir = crate::files::test_dir();
        let path = dir.join("source.mp4");
        std::fs::write(&path, b"synthetic command-planning source only")?;
        let mut req = super::super::test_request(&path);
        req.encoding = Some(profile());
        req.container = Container::Mkv;
        req.destination.set_extension("mkv");
        req.video = 5;
        req.audio = vec![
            AudioTrack {
                source: Audio::Embedded(7),
                offset_ms: 60,
                kbps: 192,
            },
            AudioTrack {
                source: Audio::Embedded(2),
                offset_ms: -50,
                kbps: 128,
            },
        ];
        let mut files = Vec::new();
        for (index, mode) in [SubtitleMode::Soft, SubtitleMode::Burn, SubtitleMode::Soft]
            .into_iter()
            .enumerate()
        {
            let path = dir.join(format!("cue-{index}.srt"));
            std::fs::write(
                &path,
                format!("1\n00:00:00,500 --> 00:00:01,700\nCue {index}\n\n"),
            )?;
            req.subtitles.push(SubtitleTrack {
                source: Sub::External(Input::read(path.clone())?),
                offset_ms: 0,
                mode,
            });
            files.push(path);
        }
        let source = json!({"streams":[
            {"index":5,"codec_type":"video","codec_name":"h264","disposition":{"attached_pic":0},"width":320,"height":192,"pix_fmt":"yuv420p",
             "color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":"tv","chroma_location":"left"},
            {"index":7,"codec_type":"audio","codec_name":"aac","channels":2,"channel_layout":"stereo","sample_rate":"48000","tags":{"language":"fra"},"disposition":{"default":1}},
            {"index":2,"codec_type":"audio","codec_name":"aac","channels":1,"channel_layout":"mono","sample_rate":"48000","tags":{"language":"eng"},"disposition":{"forced":1}}
        ]});
        let tools = Tools {
            ffmpeg: "unused-ffmpeg".into(),
            ffprobe: "unused-ffprobe".into(),
        };
        let mut cmd = Command::new("unused-ffmpeg");
        let prepared = configure(
            &mut cmd,
            &tools,
            &req,
            &source,
            &Control::default(),
            profile(),
        )?;
        assert_eq!(prepared.audio.len(), 2);
        assert_eq!(prepared.subtitles.len(), 3);
        assert_eq!(
            prepared
                .audio
                .iter()
                .map(|plan| (
                    plan.input_index,
                    plan.stream_index,
                    plan.output_ordinal,
                    plan.channels
                ))
                .collect::<Vec<_>>(),
            [(0, 7, 0, 2), (0, 2, 1, 1)]
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let first_map = args.iter().position(|a| a == "-map").unwrap();
        let inputs = args
            .iter()
            .enumerate()
            .filter(|(_, a)| a.as_str() == "-i")
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        assert_eq!(inputs.len(), 3); // input zero plus two soft stages, not burn
        assert!(inputs.iter().all(|i| *i < first_map));
        let maps: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, ["0:5", "0:7", "0:2", "1:0", "2:0"]);
        assert_eq!(args.iter().filter(|a| a.as_str() == "-vf").count(), 1);
        let filter = args.windows(2).find(|pair| pair[0] == "-vf").unwrap();
        assert_eq!(filter[1].matches("subtitles=filename=").count(), 1);
        assert!(args.contains(&"-filter:a:0".into()) && args.contains(&"-filter:a:1".into()));
        assert!(args.contains(&"-c:s:0".into()) && args.contains(&"-c:s:1".into()));
        prepared.verify()?;
        std::fs::write(&files[1], b"changed burn source")?;
        assert!(prepared.verify().is_err());
        drop(prepared);
        for file in files {
            std::fs::remove_file(file)?;
        }
        std::fs::remove_file(path)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn hdr_without_proof_refuses_before_planning_input() {
        let mut req = super::super::test_request(&std::env::current_exe().unwrap());
        req.color_mode = ColorMode::PreserveHdr10;
        let tools = Tools {
            ffmpeg: "unused-ffmpeg".into(),
            ffprobe: "unused-ffprobe".into(),
        };
        let mut cmd = Command::new("unused-ffmpeg");
        assert!(
            configure(
                &mut cmd,
                &tools,
                &req,
                &Value::Null,
                &Control::default(),
                profile()
            )
            .is_err()
        );
        assert_eq!(cmd.get_args().count(), 0);
        assert!(verify(&req, &Value::Null, &Value::Null, profile()).is_err());
    }

    #[test]
    #[ignore = "requires staged tools and existing KOMA_TEST_VIDEO_EXPORT synthetic fixture"]
    fn transcode_real_mixed_inputs_use_absolute_monotonic_maps() -> Result<()> {
        use std::{path::PathBuf, sync::atomic::Ordering};
        let dir =
            PathBuf::from(std::env::var_os("KOMA_TEST_VIDEO_EXPORT").context("fixture directory")?);
        let tools = Tools::locate()?;
        let ctl = Control::default();
        let mut req = super::super::test_request(&dir.join("vfr.mkv"));
        req.container = Container::Mkv;
        req.destination.set_extension("mkv");
        req.encoding = Some(profile());
        req.audio = vec![
            AudioTrack {
                source: Audio::Embedded(2),
                offset_ms: 75,
                kbps: 192,
            },
            AudioTrack {
                source: Audio::External(Input::read(dir.join("replace.wav"))?),
                offset_ms: -60,
                kbps: 128,
            },
            AudioTrack {
                source: Audio::Embedded(1),
                offset_ms: 0,
                kbps: 160,
            },
        ];
        req.subtitles = vec![
            SubtitleTrack {
                source: Sub::Embedded(4),
                offset_ms: 0,
                mode: SubtitleMode::Soft,
            },
            SubtitleTrack {
                source: Sub::External(Input::read(dir.join("sidecar.srt"))?),
                offset_ms: 0,
                mode: SubtitleMode::Burn,
            },
            SubtitleTrack {
                source: Sub::Embedded(3),
                offset_ms: -25,
                mode: SubtitleMode::Soft,
            },
        ];
        let source = probe::inspect(&tools, &req.source.path, &ctl)?;
        let mut cmd = tools.ffmpeg();
        let plan = configure(&mut cmd, &tools, &req, &source, &ctl, profile())?;
        assert_eq!(plan.audio.len(), 3);
        assert_eq!(plan.subtitles.len(), 3);
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let maps: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(maps, ["0:0", "0:2", "1:0", "0:1", "2:0", "3:0"]);
        let first_map = args.iter().position(|a| a == "-map").unwrap();
        assert_eq!(
            args.iter()
                .enumerate()
                .filter(|(index, a)| *index < first_map && a.as_str() == "-i")
                .count(),
            4
        );
        assert!(!args[first_map..].iter().any(|a| a == "-i"));
        plan.verify()?;
        // Cancellation must reject a new command before emitting any input.
        ctl.cancel.store(true, Ordering::Release);
        let mut cancelled = Command::new("unused-ffmpeg");
        assert!(configure(&mut cancelled, &tools, &req, &source, &ctl, profile()).is_err());
        assert_eq!(cancelled.get_args().count(), 0);
        Ok(())
    }
    #[test]
    fn only_system_mp4_with_audio_requests_priming_edit_list() -> Result<()> {
        let dir = crate::files::test_dir();
        let path = dir.join("source.mp4");
        std::fs::write(&path, b"synthetic command-planning source only")?;
        let source = json!({"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","disposition":{"attached_pic":0},"width":320,"height":192,"pix_fmt":"yuv420p",
             "color_space":"bt709","color_transfer":"bt709","color_primaries":"bt709","color_range":"tv","chroma_location":"left"},
            {"index":1,"codec_type":"audio","codec_name":"aac","channels":1,"channel_layout":"mono","sample_rate":"48000"},
        ]});
        let tools = Tools {
            ffmpeg: "unused-ffmpeg".into(),
            ffprobe: "unused-ffprobe".into(),
        };
        let mut req = super::super::test_request(&path);
        req.encoding = Some(profile());
        for (container, include_audio) in [
            (Container::Mp4, true),
            (Container::Mp4, false),
            (Container::Mkv, true),
        ] {
            req.container = container;
            req.destination.set_extension(container.extension());
            req.audio = if include_audio {
                vec![AudioTrack {
                    source: Audio::Embedded(1),
                    offset_ms: 0,
                    kbps: 128,
                }]
            } else {
                Vec::new()
            };
            let mut cmd = Command::new("unused-ffmpeg");
            let _prepared = configure(
                &mut cmd,
                &tools,
                &req,
                &source,
                &Control::default(),
                profile(),
            )?;
            let args = cmd
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>();
            let expected =
                include_audio && crate::audio::export::SYSTEM_AAC && container == Container::Mp4;
            assert_eq!(
                args.windows(2)
                    .any(|p| p[0] == "-avoid_negative_ts" && p[1] == "disabled"),
                expected
            );
            assert_eq!(
                args.windows(2)
                    .any(|p| p[0] == "-use_editlist" && p[1] == "1"),
                expected
            );
        }
        std::fs::remove_file(path)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn reject_mirror_in_metadata() {
        let matrix = |a: &str| json!({"side_data_list":[{"side_data_type":"Display Matrix","displaymatrix":a,"rotation":90}]});
        assert_eq!(
            rotation(&matrix("0: 0 -65536 0\n1: 65536 0 0\n2: 0 0 1073741824")).unwrap(),
            90.
        );
        assert!(rotation(&matrix("0: 0 -65536 0\n1: -65536 0 0\n2: 0 0 1073741824")).is_err());
    }
}
