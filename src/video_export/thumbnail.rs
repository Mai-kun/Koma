//! One read-only source thumbnail. Use the same private CLI pair, input
//! identity and bounded child lifetime as export, without probing encoders.
use super::{Control, Input, Tools, process};
use anyhow::{Result, ensure};
use std::sync::atomic::Ordering;
use std::time::Duration;

impl Control {
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

pub(crate) struct Frame {
    pub source: Input,
    pub stream: usize,
    pub origin_us: i64,
    pub time_us: u64,
    pub size: (u32, u32),
    pub turns: u8,
}

impl Frame {
    pub(crate) fn decode(&self, ctl: &Control) -> Result<Vec<u8>> {
        ctl.check()?;
        let (w, h) = self.size;
        ensure!((1..=256).contains(&w) && (1..=144).contains(&h));
        let bytes = (w * h * 4) as usize;
        let at = self
            .origin_us
            .checked_add(i64::try_from(self.time_us)?)
            .ok_or_else(|| anyhow::anyhow!("preview timestamp overflow"))?;
        let mut cmd = Tools::locate()?.ffmpeg();
        let input = Input {
            path: std::path::absolute(&self.source.path)?,
            version: self.source.version,
        };
        input.verify()?;
        cmd.args([
            "-filter_threads",
            "1",
            "-threads:v",
            "2",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov,matroska,webm,avi,mpegts,mpeg,flv,ogg,asf",
            "-copyts",
            "-noautorotate",
        ]);
        // Seek backward, then trim explicitly on the original video clock.
        // A short preroll helps sparse transport stream indexes find a GOP.
        // A plain -ss relative to the container can miss nonzero video starts.
        const PREROLL: i64 = 1_000_000;
        if self.time_us > PREROLL as u64 {
            cmd.args(["-noaccurate_seek", "-seek_timestamp", "1", "-ss"])
                .arg(format!("{}us", at - PREROLL));
        }
        let rotate = match self.turns {
            1 => "transpose=clock,",
            2 => "hflip,vflip,",
            3 => "transpose=cclock,",
            _ => "",
        };
        cmd.arg("-i")
            .arg(&input.path)
            .arg("-map")
            .arg(format!("0:{}", self.stream))
            .args(["-an", "-sn", "-dn", "-frames:v", "1", "-vf"])
            .arg(format!(
                "trim=start={at}us,{rotate}scale={w}:{h}:flags=bilinear"
            ))
            .args([
                "-fps_mode",
                "passthrough",
                "-pix_fmt",
                "rgba",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
        let rgba = process::capture(&mut cmd, ctl, bytes, Duration::from_secs(3))?;
        ensure!(rgba.len() == bytes);
        input.verify()?;
        Ok(rgba)
    }
}

#[test]
#[ignore = "requires KOMA_TEST_VIDEO_EXPORT and the candidate tools pair"]
fn preview_seek_and_cancel() {
    use std::path::PathBuf;
    let dir = PathBuf::from(std::env::var_os("KOMA_TEST_VIDEO_EXPORT").unwrap());
    for name in ["cfr.mp4", "vfr.mkv", "bframes.mp4"] {
        let ctl = Control::default();
        let mut frame = Frame {
            source: Input::read(dir.join(name)).unwrap(),
            stream: 0,
            origin_us: 0,
            time_us: 0,
            size: (160, 90),
            turns: 0,
        };
        let first = frame.decode(&ctl).unwrap();
        assert_eq!(first.len(), 160 * 90 * 4);
        frame.time_us = 1_250_000;
        assert_ne!(first, frame.decode(&ctl).unwrap());
        ctl.cancel();
        assert!(frame.decode(&ctl).is_err());
    }
}
