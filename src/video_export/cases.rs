//! Exercise the real worker without any playback or GL dependency.
use super::*;
use crate::video_tools::CropRect;
use std::time::Instant;

fn audio(source: Audio, offset_ms: i32) -> AudioTrack {
    AudioTrack {
        source,
        offset_ms,
        kbps: 128,
    }
}

fn sub(source: Sub, offset_ms: i32, mode: SubtitleMode) -> SubtitleTrack {
    SubtitleTrack {
        source,
        offset_ms,
        mode,
    }
}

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
        r.audio = vec![audio(Audio::Embedded(2), 0)];
        r.destination = dir.join(format!("{}.{}", encoder.name(), container.extension()));
        let start = Instant::now();
        caps.run(&r, &Control::default())
            .with_context(|| r.destination.display().to_string())?;
        eprintln!("{encoder:?} {container:?} {:?}", start.elapsed());
    }
    let h264 = Encoding {
        encoder: Encoder::Avc,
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
                r.subtitles = vec![sub(Sub::Embedded(4), 0, SubtitleMode::Soft)];
                r.audio = vec![audio(Audio::Embedded(2), 0)];
            }
            "replace" => {
                r.audio = vec![audio(
                    Audio::External(Input::read(dir.join("replace.wav"))?),
                    0,
                )];
                r.subtitles = vec![sub(
                    Sub::External(Input::read(dir.join("sidecar.srt"))?),
                    0,
                    SubtitleMode::Soft,
                )];
            }
            "speed" => {
                r.audio = vec![audio(Audio::Embedded(1), 100)];
                r.rate = 2.;
            }
            "burn" => {
                r.subtitles = vec![sub(Sub::Embedded(3), 0, SubtitleMode::Burn)];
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

// Use the real synthetic wave05 source (not user media): 440/660 Hz embedded
// gated pulses, 880 Hz replacement, English/French/sidecar text. The Python
// fixture oracle separately checks every pulse onset and subtitle timing.
fn check_tone(
    tools: &Tools,
    output: &Path,
    ordinal: usize,
    hz: f64,
    duration: f64,
    expected_onsets: &[f64],
    origin: f64,
) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        probe::FORMATS,
        "-i",
    ])
    .arg(output)
    .arg("-map")
    .arg(format!("0:a:{ordinal}"))
    .args(["-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"]);
    let pcm = process::capture(
        &mut cmd,
        &Control::default(),
        2 * 1024 * 1024,
        Duration::from_secs(60),
    )?;
    ensure!(pcm.len() % 2 == 0, "Invalid decoded PCM");
    let samples: Vec<_> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect();
    ensure!(
        (samples.len() as f64 / 48_000.0 - duration).abs() <= 0.065,
        "Wrong decoded sample count"
    );
    // Actual output timing, not just stream identity: detect activity in
    // 5ms windows and include the muxed audio start relative to video.
    let mut previous = false;
    let mut onsets = Vec::new();
    for (n, window) in samples.chunks(240).enumerate() {
        let active = window.iter().any(|sample| sample.unsigned_abs() > 4000);
        if active && !previous {
            onsets.push(n as f64 * 0.005 + origin);
        }
        previous = active;
    }
    ensure!(
        onsets.len() == expected_onsets.len()
            && onsets
                .iter()
                .zip(expected_onsets)
                .all(|(got, want)| (got - want).abs() <= 0.035),
        "Audio row {ordinal} expected {expected_onsets:?}, got {onsets:?}"
    );
    // Select active 20 ms windows away from pulse edges and count upward
    // crossings, tolerance includes one crossing of quantization per window.
    let mut estimates = Vec::new();
    for window in samples.as_chunks::<960>().0 {
        if window.iter().filter(|x| x.unsigned_abs() > 2000).count() < 400 {
            continue;
        }
        let crossings = window.windows(2).filter(|p| p[0] <= 0 && p[1] > 0).count();
        estimates.push(crossings as f64 * 50.0);
    }
    ensure!(!estimates.is_empty(), "Missing audio pulses");
    estimates.sort_by(f64::total_cmp);
    let median = estimates[estimates.len() / 2];
    ensure!(
        (median - hz).abs() <= 75.0,
        "Audio row {ordinal} expected {hz}Hz, got {median}Hz"
    );
    Ok(())
}

#[test]
#[ignore = "requires fresh wave05 fixture directory and staged tools"]
fn staged_multistream_cases() -> Result<()> {
    let dir =
        PathBuf::from(std::env::var_os("KOMA_TEST_VIDEO_EXPORT").context("fixture directory")?);
    let caps = Caps::discover(&Control::default())?;
    let ctl = Control::default();
    let mut r = test_request(&dir.join("vfr.mkv"));
    r.encoding = Some(Encoding {
        encoder: Encoder::Avc,
        kbps: 2400,
        quality: None,
        preset: 1,
        size: None,
    });
    r.start = 500_000;
    r.end = 2_500_000;
    // Explicit non-source order, with independent signed offsets. Keep both
    // existing language/flag identities and a third external replacement row.
    r.audio = vec![
        audio(Audio::Embedded(2), -100),
        audio(Audio::External(Input::read(dir.join("replace.wav"))?), 120),
        audio(Audio::Embedded(1), 0),
    ];
    r.subtitles = vec![
        sub(Sub::Embedded(4), -100, SubtitleMode::Soft),
        sub(
            Sub::External(Input::read(dir.join("sidecar.srt"))?),
            120,
            SubtitleMode::Soft,
        ),
        sub(Sub::Embedded(3), 0, SubtitleMode::Soft),
    ];
    for container in [Container::Mkv, Container::Mp4] {
        r.container = container;
        let ext = container.extension();
        r.subtitles[1].mode = SubtitleMode::Soft;
        for rate in [1.0, 0.5, 1.5, 2.0] {
            r.rate = rate;
            r.destination = dir.join(format!("multi-rate-{}.{ext}", (rate * 10.0) as u32));
            caps.run(&r, &ctl)?;
            let result = probe::inspect(&caps.tools, &r.destination, &ctl)?;
            ensure!(
                result["streams"].as_array().is_some_and(|s| s.len() == 7),
                "Wrong stream count"
            );
            let video_origin = probe::origin(probe::stream(&result, 0, "video")?)? as f64 / 1e6;
            for (i, (hz, pulse)) in [(660.0, 0.5), (880.0, 0.75), (440.0, 0.25)]
                .into_iter()
                .enumerate()
            {
                let audio_origin =
                    probe::origin(probe::stream(&result, 1 + i, "audio")?)? as f64 / 1e6;
                let shift = f64::from(r.audio[i].offset_ms) / 1000.0;
                let onset: Vec<_> = (0..4)
                    .filter_map(|n| {
                        let t = f64::from(n) + pulse + shift;
                        (t < 2.5 && t + 0.12 > 0.5).then_some((t - 0.5).max(0.0) / rate)
                    })
                    .collect();
                check_tone(
                    &caps.tools,
                    &r.destination,
                    i,
                    hz * rate,
                    2.0 / rate,
                    &onset,
                    audio_origin - video_origin,
                )?;
            }
            for (i, label) in ["French", "sidecar", "English"].into_iter().enumerate() {
                let mut cmd = caps.tools.ffmpeg();
                cmd.args([
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    probe::FORMATS,
                    "-i",
                ])
                .arg(&r.destination)
                .arg("-map")
                .arg(format!("0:s:{i}"))
                .args(["-c:s", "srt", "-f", "srt", "pipe:1"]);
                let text = process::capture(&mut cmd, &ctl, 128 * 1024, Duration::from_secs(60))?;
                let actual = crate::media::subtitles::parse_srt(std::str::from_utf8(&text)?);
                let shift = i64::from(r.subtitles[i].offset_ms) * 1000;
                let expected: Vec<_> = [
                    (100_000, 800_000),
                    (1_250_000, 1_750_000),
                    (2_100_000, 3_000_000),
                    (3_500_000, 3_950_000),
                ]
                .into_iter()
                .enumerate()
                .filter_map(|(n, (a, b))| {
                    let a = (a + shift).max(r.start);
                    let b = (b + shift).min(r.end);
                    (b > a).then_some((
                        n + 1,
                        (a - r.start) as f64 / 1e6 / rate,
                        (b - r.start) as f64 / 1e6 / rate,
                    ))
                })
                .collect();
                ensure!(
                    actual.len() == expected.len(),
                    "Subtitle row {i} cue count mismatch"
                );
                for (event, (number, start, end)) in actual.iter().zip(expected) {
                    ensure!(
                        event.text == format!("{label} {number}")
                            && (event.start_us as f64 / 1e6 - video_origin - start).abs() <= 0.03
                            && (event.end_us as f64 / 1e6 - video_origin - end).abs() <= 0.03,
                        "Subtitle row {i} text or timing mismatch: {:?}",
                        event.text
                    );
                }
            }
            r.verify_inputs()?;
        }
        r.rate = 1.0;
        r.subtitles[1].mode = SubtitleMode::Burn;
        r.destination = dir.join(format!("multi-burn-two-soft.{ext}"));
        caps.run(&r, &ctl)?;
        let result = probe::inspect(&caps.tools, &r.destination, &ctl)?;
        ensure!(
            result["streams"].as_array().is_some_and(|s| s.len() == 6),
            "Wrong soft / burn count"
        );
        // Sidecar's first cue crosses the in point (source [.220,.920)
        // after its +120ms shift); it must affect the first decoded picture.
        // Compare the same encoded/decoded picture with and without burn,
        // requiring local visible changes where captions render.
        let first_gray = |path: &Path| -> Result<Vec<u8>> {
            let mut cmd = caps.tools.ffmpeg();
            cmd.args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                probe::FORMATS,
                "-i",
            ])
            .arg(path)
            .args([
                "-map",
                "0:v:0",
                "-frames:v",
                "1",
                "-pix_fmt",
                "gray",
                "-threads:v",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
            process::capture(&mut cmd, &ctl, 128 * 1024, Duration::from_secs(60))
        };
        let plain = first_gray(&dir.join(format!("multi-rate-10.{ext}")))?;
        let burned = first_gray(&r.destination)?;
        ensure!(
            plain.len() == 320 * 192 && burned.len() == plain.len(),
            "Wrong decoded burn raster"
        );
        let changed = plain
            .iter()
            .zip(&burned)
            .skip(320 * 96)
            .filter(|(a, b)| a.abs_diff(**b) > 18)
            .count();
        ensure!(changed > 20, "Burn did not visibly affect decoded picture");
        r.verify_inputs()?;

        // Reject invalid multi-copy, duplicate and cancelled requests before publishing.
        let mut bad = r.clone();
        bad.encoding = None;
        bad.destination = dir.join(format!("rejected-multi-copy.{ext}"));
        assert!(caps.run(&bad, &ctl).is_err() && !bad.destination.exists());
        bad = r.clone();
        bad.audio.push(bad.audio[0].clone());
        bad.destination = dir.join(format!("rejected-duplicate.{ext}"));
        assert!(caps.run(&bad, &ctl).is_err() && !bad.destination.exists());
        let cancelled = Control::default();
        cancelled.cancel.store(true, Ordering::Release);
        r.destination = dir.join(format!("rejected-cancelled-multi.{ext}"));
        assert!(caps.run(&r, &cancelled).is_err() && !r.destination.exists());
        r.verify_inputs()?;
    }
    Ok(())
}
