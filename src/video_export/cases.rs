//! Exercise the real worker without any playback or GL dependency.
use super::*;
use crate::video_tools::CropRect;
use std::time::Instant;

#[test]
#[ignore = "needs fresh wave05_fixtures.py directory and staged tools"]
fn staged_advanced_cases() -> Result<()> {
    let dir =
        PathBuf::from(std::env::var_os("KOMA_TEST_VIDEO_EXPORT").context("fixture directory")?);
    let caps = Caps::discover(&Control::default())?;
    eprintln!("Verified pairs {:?}", caps.verified);
    for &(container, encoder) in &caps.verified {
        let mut r = test_request(&dir.join("vfr.mkv"));
        r.start = 500_000;
        r.end = 2_500_000;
        r.container = container;
        r.encoding = Some(Encoding {
            encoder,
            kbps: 2000,
            quality: None,
            preset: 1,
            size: None,
        });
        r.audio = Audio::Embedded(2);
        r.destination = dir.join(format!("{}.{}", encoder.name(), container.extension()));
        let start = Instant::now();
        caps.run(&r, &Control::default())
            .with_context(|| r.destination.display().to_string())?;
        eprintln!("{encoder:?} {container:?} {:?}", start.elapsed());
    }
    let h264 = Encoding {
        encoder: Encoder::OpenH264,
        kbps: 2400,
        quality: None,
        preset: 1,
        size: None,
    };
    for (name, input) in [
        ("vfr-soft", "vfr.mkv"),
        ("replace", "cfr.mp4"),
        ("rotated", "rotated.mp4"),
        ("bframes", "bframes.mp4"),
        ("delayed", "delayed.mp4"),
        ("speed", "cfr.mp4"),
        ("grade", "copy.mp4"),
        ("burn", "vfr.mkv"),
        ("crop", "copy.mp4"),
        ("odd", "odd.mkv"),
        ("one", "copy.mp4"),
        ("empty", "copy.mp4"),
        ("pq", "hdr.mkv"),
    ] {
        let mut r = test_request(&dir.join(input));
        r.start = 500_000;
        r.end = 2_500_000;
        r.encoding = Some(h264);
        r.destination = dir.join(format!("out-{name}.mp4"));
        match name {
            "vfr-soft" => {
                r.sub = Sub::Embedded(4);
                r.audio = Audio::Embedded(2);
            }
            "replace" => {
                r.audio = Audio::External(Input::read(dir.join("replace.wav"))?);
                r.sub = Sub::External(Input::read(dir.join("sidecar.srt"))?);
            }
            "speed" => {
                r.audio = Audio::Embedded(1);
                r.rate = 2.;
                r.audio_ms = 100;
            }
            "burn" => {
                r.sub = Sub::Embedded(3);
                r.burn = true;
            }
            "delayed" => r.origin = 3_000_000,
            "grade" => r.edits.color.brightness = 0.1,
            "crop" => {
                r.edits.crop = Some(CropRect::new(0.125, 0.125, 0.875, 0.875));
                r.edits.quarter_turns = 1;
                r.edits.flip_h = true;
            }
            "odd" => {
                r.encoding = Some(Encoding {
                    size: Some((300, 180)),
                    ..h264
                })
            }
            "one" => r.end = r.start + 1,
            "empty" => {
                r.start += 1;
                r.end = r.start + 1;
            }
            _ => {}
        }
        let result = caps.run(&r, &Control::default());
        if matches!(name, "empty" | "pq") {
            assert!(result.is_err() && !r.destination.exists());
        } else {
            result.context(name)?;
        }
        eprintln!("checked {name}");
    }
    Ok(())
}
