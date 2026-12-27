//! CLI profiles shared by capability trials and the real offline encode.
use super::Container;
use anyhow::{Result, ensure};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    OpenH264,
    Kvazaar,
    Vp9,
    Av1,
    NvH264,
    NvHevc,
}

impl Encoder {
    pub const ALL: [Self; 6] = [
        Self::OpenH264,
        Self::Kvazaar,
        Self::Vp9,
        Self::Av1,
        Self::NvH264,
        Self::NvHevc,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::OpenH264 => "libopenh264",
            Self::Kvazaar => "libkvazaar",
            Self::Vp9 => "libvpx-vp9",
            Self::Av1 => "libaom-av1",
            Self::NvH264 => "h264_nvenc",
            Self::NvHevc => "hevc_nvenc",
        }
    }

    pub fn codec(self) -> &'static str {
        match self {
            Self::OpenH264 | Self::NvH264 => "h264",
            Self::Kvazaar | Self::NvHevc => "hevc",
            Self::Vp9 => "vp9",
            Self::Av1 => "av1",
        }
    }

    /// Also require a successful runtime probe. AV1 in MP4 lost chroma
    /// location in the staged CLI even when passed explicit frame tags.
    pub fn supports(self, container: Container) -> bool {
        match self {
            Self::Vp9 | Self::Av1 => matches!(container, Container::Mkv | Container::Webm),
            _ => matches!(container, Container::Mkv | Container::Mp4),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Encoding {
    pub encoder: Encoder,
    pub kbps: u32,
    /// When present, replaces the bitrate target with QP, CRF or CQ.
    pub quality: Option<u8>,
    pub preset: u8,
    pub size: Option<(u32, u32)>,
}

impl Encoding {
    /// Check the final raster after resolving the user's crop and rotation.
    pub fn validate(self, container: Container, (w, h): (u32, u32)) -> Result<()> {
        ensure!(
            self.encoder.supports(container),
            "Этот кодировщик недоступен для выбранного контейнера"
        );
        ensure!(
            w >= 2 && h >= 2 && w.is_multiple_of(2) && h.is_multiple_of(2),
            "Для YUV 4:2:0 задайте чётную ширину и высоту"
        );
        if matches!(self.encoder, Encoder::NvH264 | Encoder::NvHevc) {
            ensure!(
                w >= 160 && h >= 144,
                "Для NVENC нужен размер от 160×144. Выберите программный кодировщик."
            );
        }
        ensure!(self.preset <= 2, "Неизвестный режим кодирования");
        if self.encoder == Encoder::OpenH264 {
            ensure!(
                self.quality.is_none() && self.preset == 1,
                "Для OpenH264 доступен только целевой битрейт"
            );
        }
        if let Some(q) = self.quality {
            ensure!((1..=51).contains(&q), "Укажите качество от 1 до 51");
        } else {
            ensure!(
                (1..=200_000).contains(&self.kbps),
                "Укажите видеобитрейт от 1 до 200000 кбит/с"
            );
        }
        Ok(())
    }

    /// Append the validated profile. The caller supplies the trim filter's
    /// time base, frame color properties, maps and explicit output muxer.
    pub(super) fn configure(self, cmd: &mut Command) {
        cmd.args([
            "-fps_mode:v",
            "passthrough",
            "-enc_time_base:v",
            "filter",
            "-c:v",
            self.encoder.name(),
            "-threads:v",
            "2",
            "-pix_fmt",
            "yuv420p",
        ]);
        let preset = usize::from(self.preset);
        match self.encoder {
            Encoder::OpenH264 => {
                // Preserving every picture takes precedence over hitting a
                // strict bitrate. The requested bitrate is a soft target.
                cmd.args([
                    "-profile:v",
                    "high",
                    "-allow_skip_frames",
                    "0",
                    "-rc_mode",
                    "bitrate",
                ]);
            }
            Encoder::Kvazaar => {
                let speed = ["ultrafast", "fast", "medium"][preset];
                let mut params = format!("preset={speed},threads=2,owf=1");
                if let Some(q) = self.quality {
                    params.push_str(&format!(",qp={q}"));
                }
                cmd.arg("-kvazaar-params").arg(params);
            }
            Encoder::Vp9 | Encoder::Av1 => {
                let speeds = if self.encoder == Encoder::Vp9 {
                    ["5", "3", "1"]
                } else {
                    ["8", "6", "4"]
                };
                cmd.args(["-cpu-used", speeds[preset], "-lag-in-frames", "8"]);
                if let Some(q) = self.quality {
                    cmd.arg("-crf").arg(q.to_string());
                }
            }
            Encoder::NvH264 | Encoder::NvHevc => {
                cmd.args(["-preset", ["p2", "p4", "p6"][preset], "-rc", "vbr"]);
                if let Some(q) = self.quality {
                    cmd.arg("-cq").arg(q.to_string());
                }
            }
        }
        cmd.arg("-b:v").arg(if self.quality.is_some() {
            "0".to_owned()
        } else {
            format!("{}k", self.kbps)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(encoder: Encoder) -> Encoding {
        Encoding {
            encoder,
            kbps: 1200,
            quality: None,
            preset: 1,
            size: None,
        }
    }

    fn args(enc: Encoding) -> Vec<String> {
        let mut cmd = Command::new("ffmpeg");
        enc.configure(&mut cmd);
        cmd.get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn profiles_keep_vfr_and_explicit_codec() {
        for encoder in Encoder::ALL {
            let enc = profile(encoder);
            enc.validate(Container::Mkv, (320, 192)).unwrap();
            let args = args(enc);
            for pair in [
                ["-fps_mode:v", "passthrough"],
                ["-enc_time_base:v", "filter"],
                ["-c:v", encoder.name()],
                ["-threads:v", "2"],
                ["-b:v", "1200k"],
            ] {
                assert!(args.windows(2).any(|s| s == pair));
            }
            assert!(!args.iter().any(|arg| arg == "-r"));
        }
    }

    #[test]
    fn reject_invalid_container_dimensions_and_controls() {
        let mut enc = profile(Encoder::OpenH264);
        assert!(enc.validate(Container::Webm, (320, 192)).is_err());
        assert!(enc.validate(Container::Mp4, (319, 192)).is_err());
        enc.quality = Some(21);
        assert!(enc.validate(Container::Mp4, (320, 192)).is_err());
        enc.encoder = Encoder::NvHevc;
        assert!(enc.validate(Container::Mp4, (128, 128)).is_err());
        enc.encoder = Encoder::Av1;
        assert!(enc.validate(Container::Mp4, (320, 192)).is_err());
        enc.quality = Some(52);
        assert!(enc.validate(Container::Webm, (320, 192)).is_err());
        enc.quality = None;
        enc.kbps = 0;
        assert!(enc.validate(Container::Webm, (320, 192)).is_err());
        enc.kbps = 1200;
        enc.preset = 3;
        assert!(enc.validate(Container::Webm, (320, 192)).is_err());
    }

    #[test]
    fn quality_modes_replace_bitrate() {
        for (encoder, option) in [
            (
                Encoder::Kvazaar,
                ["-kvazaar-params", "preset=fast,threads=2,owf=1,qp=21"],
            ),
            (Encoder::Av1, ["-crf", "21"]),
            (Encoder::Vp9, ["-crf", "21"]),
            (Encoder::NvH264, ["-cq", "21"]),
            (Encoder::NvHevc, ["-cq", "21"]),
        ] {
            let mut enc = profile(encoder);
            enc.quality = Some(21);
            enc.validate(Container::Mkv, (320, 192)).unwrap();
            let args = args(enc);
            assert!(args.windows(2).any(|s| s == option));
            assert!(args.windows(2).any(|s| s == ["-b:v", "0"]));
        }
    }
}
