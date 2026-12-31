//! One on-demand discovery per export UI session. Listing an encoder does
//! not establish that a device can initialize or produce a usable container.
use super::{
    ColorMode, Container, Control, Encoder, Encoding, Request, Tools, command, probe, process,
};
use crate::files::StagedFile;
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, path::Path, time::Duration};

#[derive(Clone, Debug)]
pub struct Caps {
    pub tools: Tools,
    pub containers: Vec<Container>,
    pub verified: Vec<(Container, Encoder)>,
    encoders: HashSet<String>,
    filters: HashSet<String>,
    srt_muxer: bool,
}

fn listing(path: &Path, option: &str, ctl: &Control) -> Result<String> {
    let bytes = process::capture(
        command(path).args(["-hide_banner", option]),
        ctl,
        512 * 1024,
        Duration::from_secs(10),
    )
    .with_context(|| format!("Не удалось получить {option}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// Do not match aliases in descriptions or experimental codecs.
fn names(text: &str, prefix: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let flags = words.next()?;
            let name = words.next()?;
            (flags.starts_with(prefix) && !flags.contains('X') && name != "=")
                .then(|| name.to_owned())
        })
        .collect()
}

fn protocols(text: &str) -> Result<()> {
    let (input, output) = text
        .split_once("Output:")
        .context("Нет списка протоколов FFmpeg")?;
    ensure!(
        input.lines().any(|line| line.trim() == "file"),
        "FFmpeg не читает локальные файлы"
    );
    for name in ["fd", "pipe"] {
        ensure!(
            output.lines().any(|line| line.trim() == name),
            "FFmpeg не поддерживает вывод через {name}"
        );
    }
    Ok(())
}

impl Caps {
    pub fn discover(ctl: &Control) -> Result<Self> {
        ctl.check()?;
        let tools = Tools::locate()?;
        for (path, tool) in [(&tools.ffmpeg, "ffmpeg"), (&tools.ffprobe, "ffprobe")] {
            let text = listing(path, "-version", ctl)?;
            let mut fields = text.split_whitespace();
            ensure!(
                fields.next() == Some(tool) && fields.next() == Some("version"),
                "Не удалось определить версию {tool}"
            );
            let version = fields.next().context("Нет номера версии")?;
            tracing::info!(target:"export", tool, version, "CLI");
        }
        let list = |arg| listing(&tools.ffmpeg, arg, ctl);
        protocols(&list("-protocols")?)?;
        let muxers = names(&list("-muxers")?, "E");
        let containers: Vec<_> = [Container::Mp4, Container::Mkv, Container::Webm]
            .into_iter()
            .filter(|c| muxers.contains(c.muxer()))
            .collect();
        ensure!(
            !containers.is_empty() && muxers.contains("null"),
            "Нужны мультиплексоры FFmpeg null и MP4, MKV или WebM"
        );
        let filters = names(&list("-filters")?, "");
        let mut encoders = names(&list("-encoders")?, "");
        if crate::audio::export::SYSTEM_AAC
            && encoders.contains(crate::audio::export::AAC_ENCODER)
            && let Err(err) = tools.trial_aac_impl(ctl, true)
        {
            ctl.check()?;
            tracing::warn!(target:"export", %err, "Проверка AAC Windows не пройдена");
            encoders.remove(crate::audio::export::AAC_ENCODER);
        }
        let formats = names(&list("-pix_fmts")?, "IO");
        let bsfs = list("-bsfs")?;
        // No Annex B or ADTS inputs in Quick. Record automatic framing
        // helpers for diagnostics without requiring an unused conversion.
        for bsf in [
            "aac_adtstoasc",
            "extract_extradata",
            "h264_mp4toannexb",
            "hevc_mp4toannexb",
        ] {
            let available = bsfs.lines().any(|line| line.trim() == bsf);
            tracing::debug!(target:"export", bsf, available, "bitstream filter");
        }

        let mut verified = Vec::new();
        if formats.contains("yuv420p")
            && [
                "testsrc2",
                "settb",
                "setpts",
                "trim",
                "format",
                "setparams",
                "scale",
                "setsar",
            ]
            .iter()
            .all(|&f| filters.contains(f))
        {
            for &container in &containers {
                for encoder in Encoder::ALL {
                    if !encoder.supports(container) || !encoders.contains(encoder.name()) {
                        continue;
                    }
                    match trial(&tools, container, encoder, ctl) {
                        Ok(()) => verified.push((container, encoder)),
                        Err(err) => {
                            ctl.check()?;
                            tracing::warn!(target:"export", ?encoder, ?container, %err, "Пробное кодирование не удалось");
                        }
                    }
                }
            }
        }
        Ok(Self {
            tools,
            containers,
            verified,
            encoders,
            filters,
            srt_muxer: muxers.contains("srt"),
        })
    }

    /// HDR10 is a separate capability, not inferred from SDR encoder names.
    /// No controlled, actual HDR10 qualification receipt is available yet.
    pub fn preserve_hdr10_available(&self) -> bool {
        false
    }

    pub fn check(&self, req: &Request) -> Result<()> {
        req.validate()?;
        if req.color_mode == ColorMode::PreserveHdr10 {
            super::color::preserve_hdr10_unavailable()?;
        }
        ensure!(
            self.containers.contains(&req.container),
            "Контейнер недоступен в FFmpeg"
        );
        let Some(settings) = req.encoding else {
            return super::copy::eligible(req);
        };
        ensure!(
            self.verified.contains(&(req.container, settings.encoder)),
            "Кодировщик не прошёл проверку для этого контейнера. Выберите другой."
        );
        let filters = |needed: &[&str]| -> Result<()> {
            for &name in needed {
                ensure!(self.filters.contains(name), "Нет фильтра FFmpeg {name}");
            }
            Ok(())
        };
        let encoder = |name: &str| -> Result<()> {
            ensure!(
                self.encoders.contains(name),
                "Нет кодировщика FFmpeg {name}"
            );
            Ok(())
        };
        filters(&["crop", "transpose", "hflip", "vflip", "setdar"])?;
        if req.edits.color.has_point_ops() {
            filters(&["lutrgb", "geq"])?;
        }
        if !req.audio.is_empty() {
            filters(&["atrim", "asetpts", "aresample", "asetrate", "apad"])?;
            encoder(super::audio::encoder(req.container))?;
        }
        if !req.subtitles.is_empty() {
            ensure!(self.srt_muxer, "Нет вывода SRT в FFmpeg");
            if req.has_burn() {
                filters(&["subtitles"])?;
            }
            if req.soft_count() > 0 {
                encoder(match req.container {
                    Container::Mp4 => "mov_text",
                    Container::Mkv => "srt",
                    Container::Webm => "webvtt",
                })?;
            }
        }
        Ok(())
    }
}

impl Tools {
    pub(crate) fn trial_aac(&self, ctl: &Control) -> Result<()> {
        self.trial_aac_impl(ctl, false)
    }

    fn trial_aac_impl(&self, ctl: &Control, primed_video: bool) -> Result<()> {
        let mut cmd = self.ffmpeg();
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "sine=r=48000:d=0.125",
            "-ac",
            "2",
            "-c:a",
            crate::audio::export::AAC_ENCODER,
            "-b:a",
            "128k",
        ]);
        if primed_video {
            cmd.args([
                "-af",
                super::audio::AAC_PREROLL_FILTER,
                "-avoid_negative_ts",
                "disabled",
                "-use_editlist",
                "1",
                "-f",
                "mp4",
            ]);
        } else {
            cmd.args(["-f", "ipod"]);
        }
        StagedFile::write(&std::env::temp_dir().join("koma-trial"), |file, path| {
            process::encode(&mut cmd, file, ctl, Duration::from_secs(10))?;
            self.verify_aac(path, 48_000, 2, ctl)?;
            if primed_video {
                let output = super::probe::inspect(self, path, ctl)?;
                super::probe::verify_aac_preroll(
                    self,
                    path,
                    0,
                    super::probe::stream(&output, 0, "audio")?,
                    6000,
                    ctl,
                )?;
            }
            Ok(())
        })?;
        Ok(())
    }

    pub(crate) fn verify_aac(
        &self,
        path: &std::path::Path,
        rate: u32,
        channels: u16,
        ctl: &Control,
    ) -> Result<()> {
        let mut probe = self.ffprobe();
        probe
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov",
                "-select_streams",
                "a:0",
                "-read_intervals",
                "%+#8",
                "-count_frames",
                "-show_entries",
                "stream=codec_name,profile,sample_rate,channels,nb_read_frames",
                "-of",
                "json",
                "-i",
            ])
            .arg(path);
        let info = process::capture(&mut probe, ctl, 4096, Duration::from_secs(10))?;
        let data: serde_json::Value = serde_json::from_slice(&info)?;
        let audio = &data["streams"][0];
        ensure!(
            audio["codec_name"] == "aac"
                && audio["profile"] == "LC"
                && audio["sample_rate"]
                    .as_str()
                    .and_then(|s| s.parse::<u32>().ok())
                    == Some(rate)
                && audio["channels"] == channels
                && audio["nb_read_frames"]
                    .as_str()
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|n| n > 0),
            "Не удалось декодировать файл AAC-LC"
        );
        Ok(())
    }
}

fn trial(tools: &Tools, container: Container, encoder: Encoder, ctl: &Control) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    let vf = concat!(
        "settb=AVTB,format=yuv420p,",
        "setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    );
    cmd.args(["-filter_threads", "1", "-threads", "1"])
        .args(["-f", "lavfi", "-i", "testsrc2=s=320x192:r=20:d=0.15"])
        .args(["-vf", vf, "-color_range", "tv", "-colorspace", "bt709"])
        .args(["-color_primaries", "bt709", "-color_trc", "bt709"])
        .args(["-chroma_sample_location", "left"]);
    Encoding {
        encoder,
        kbps: 1200,
        quality: None,
        preset: 1,
        size: None,
    }
    .configure(&mut cmd);
    cmd.args(["-f", container.muxer()]);
    // StagedFile chooses a unique sibling with create_new. Never publish.
    StagedFile::write(&std::env::temp_dir().join("koma-trial"), |file, path| {
        process::encode(&mut cmd, file, ctl, Duration::from_secs(30))?;
        let result = probe::inspect(tools, path, ctl)?;
        let video = probe::stream(&result, 0, "video")?;
        ensure!(
            video["codec_name"] == encoder.codec()
                && video["width"] == 320
                && video["height"] == 192
                && super::color::yuv420(video)
                && video["color_space"] == "bt709"
                && video["color_transfer"] == "bt709"
                && video["color_primaries"] == "bt709"
                && video["chroma_location"] == "left"
                && video["color_range"] == "tv"
                && result["format"]["format_name"]
                    .as_str()
                    .is_some_and(|s| s.split(',').any(|name| name == container.muxer())),
            "Параметры пробного файла отличаются от ожидаемых"
        );
        if cfg!(all(windows, feature = "windows-system-codecs")) {
            // Metadata alone can survive a broken encode or a missing transform.
            let mut probe = tools.ffprobe();
            probe
                .args([
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    probe::FORMATS,
                    "-select_streams",
                    "v:0",
                    "-count_frames",
                    "-show_entries",
                    "stream=nb_read_frames",
                    "-of",
                    "csv=p=0",
                    "-i",
                ])
                .arg(path);
            let frames = process::capture(&mut probe, ctl, 1024, Duration::from_secs(30))?;
            ensure!(
                frames.trim_ascii() == b"3",
                "Не удалось декодировать три пробных кадра"
            );
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_nonexperimental_names_and_direction() {
        let encoders = names(
            " V....D h264_nvenc mentions libx264\n A..X.D opus\n V..... = Video",
            "",
        );
        assert_eq!(encoders, HashSet::from(["h264_nvenc".to_owned()]));
        assert!(!names("IO... yuv420p10le\nI.... yuv420p", "IO").contains("yuv420p"));
        assert!(protocols("Input:\r\n file\r\nOutput:\r\n fd\r\n pipe\r\n").is_ok());
        assert!(protocols("Input:\n file\n fd\nOutput:\n pipe\n").is_err());
    }
    #[test]
    #[ignore = "requires staged Windows FFmpeg and ffprobe"]
    fn detect_staged_encoders() -> Result<()> {
        let caps = Caps::discover(&Control::default())?;
        eprintln!("Verified pairs: {:?}", caps.verified);
        assert!(caps.verified.contains(&(Container::Mp4, Encoder::Avc)));
        assert!(caps.verified.contains(&(Container::Webm, Encoder::Vp9)));
        Ok(())
    }
}
