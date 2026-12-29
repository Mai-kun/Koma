//! Explicit, local diagnostic preview. Build a report from known fields only.
//! Never forward raw logs, paths, EXIF, media tags, device names or profile data.
use crate::{
    AudioInfoSlot, MainWindow, Options, latest::latest_worker, media::audio_dec::TrackInfo,
    player::Player, render::Renderer,
};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::Read;
use std::rc::Rc;
use std::sync::atomic::Ordering;

fn revision(reader: impl Read) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Build {
        version: String,
        revision: String,
    }
    let build: Build =
        serde_json::from_reader(std::io::BufReader::new(reader.take(256 * 1024))).ok()?;
    (build.version == env!("CARGO_PKG_VERSION")
        && build.revision.len() == 40
        && build.revision.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(build.revision)
}

fn package_revision() -> Option<String> {
    let path = std::env::current_exe()
        .ok()?
        .with_file_name("BUILD-INFO.json");
    if !path.is_file() {
        return None;
    }
    revision(std::fs::File::open(path).ok()?)
}

// Only for values from GL and decoder APIs. Never feed user-supplied fields
// through this filter in an attempt to sanitize arbitrary text.
fn label(s: &str) -> &str {
    if !s.is_empty()
        && s.len() <= 160
        && s.chars()
            .all(|c| c.is_alphanumeric() || " ,._()-+[]".contains(c))
    {
        s
    } else {
        "—"
    }
}

fn audio_line(info: &TrackInfo) -> String {
    let decoder = if cfg!(all(windows, feature = "windows-system-codecs"))
        && info.backend == "FFmpeg"
        && info.codec.eq_ignore_ascii_case("aac")
    {
        "Media Foundation"
    } else {
        info.backend
    };
    let mut line = format!(
        "Аудио  {} · {} · {} Гц · {} кан.",
        label(decoder),
        label(&info.codec),
        info.sample_rate,
        info.channels
    );
    if let Some(bits) = info.bits_per_sample {
        let _ = write!(line, " · {bits} бит");
    }
    line
}

fn snapshot(mode: i32, renderer: &Renderer, player: &Player, audio: &AudioInfoSlot) -> String {
    let mut report = String::new();
    if let Some((gpu, version)) = &renderer.graphics {
        // NVIDIA appends capabilities as /PCIe/SSE2 to the adapter name.
        let model = gpu
            .split_once("/PCIe")
            .map_or(gpu.as_str(), |(name, _)| name);
        let _ = writeln!(report, "GPU  {}\nOpenGL  {}", label(model), label(version));
    }
    if mode == 1
        && let Some(img) = renderer.image_pass().active_image()
    {
        let _ = writeln!(
            report,
            "Изображение  {} · {}×{} · {} бит · HDR {}",
            label(&img.meta.signature),
            img.width,
            img.height,
            img.bit_depth,
            img.hdr
        );
        if let Some(d) = img.decode_duration {
            let _ = writeln!(report, "Декодирование  {} мс", d.as_millis());
        }
    }
    if mode == 3
        && let Some(session) = player.video_session()
    {
        let info = &session.info;
        let _ = writeln!(
            report,
            "Видео  {} · {}×{} · {:.3} fps · {} бит\nЦвет  {} · {} · {} · {} · HDR {}",
            label(&info.container),
            info.width,
            info.height,
            info.fps,
            info.bit_depth,
            label(&info.matrix),
            label(&info.primaries),
            label(&info.transfer),
            label(&info.range),
            label(&info.hdr_meta)
        );
        // Reuse the live counters. This formatter contains only the decoder
        // identifiers, playback clock and numeric renderer statistics.
        report.push_str(
            &renderer
                .video_pass()
                .diagnostics(session.hw_flag.load(Ordering::Relaxed)),
        );
        report.push('\n');
    }
    if matches!(mode, 2 | 3)
        && let Some(info) = audio.borrow().as_ref()
    {
        let _ = writeln!(report, "{}", audio_line(info));
    }
    if player.output_available() {
        let role = if player.selected_output().is_some() {
            "выбранный"
        } else {
            "системный"
        };
        let _ = writeln!(
            report,
            "Выход CPAL  {role} · {} Гц · опустошений буфера {}",
            player.sample_rate(),
            player.audio_underruns()
        );
    } else {
        report.push_str("Выход CPAL не активен\n");
    }
    report
}

fn complete(snapshot: String) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let revision = package_revision().unwrap_or_else(|| "—".into());
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    #[cfg(windows)]
    let build =
        crate::paths::defaults::build_number().map_or_else(String::new, |v| format!(" {v}"));
    #[cfg(not(windows))]
    let build = String::new();
    let mut report = format!(
        "Koma {version} · {os}{build} · {arch}\nGit  {revision}\nSlint · FemtoVG · libplacebo\n{snapshot}"
    );
    report.push_str("\nПоследние метки запуска\n");
    for (ms, phase) in crate::prof::recent_marks() {
        let _ = writeln!(report, "{ms} мс  {phase}");
    }
    report
}

pub fn install(
    ui: &MainWindow,
    renderer: Rc<RefCell<Renderer>>,
    player: Rc<RefCell<Player>>,
    audio: AudioInfoSlot,
) {
    let weak = ui.as_weak();
    let submit = latest_worker("diagnostics", move |snapshot: String| {
        let report = complete(snapshot);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let options = ui.global::<Options>();
            options.set_diagnostic_report(report.into());
            options.set_diagnostic_busy(false);
        });
    });
    let weak = ui.as_weak();
    ui.global::<Options>().on_diagnose(move || {
        let Some(ui) = weak.upgrade() else { return };
        let options = ui.global::<Options>();
        if !options.get_diagnostic_busy() {
            options.set_diagnostic_busy(true);
            submit(snapshot(
                ui.get_media_mode(),
                &renderer.borrow(),
                &player.borrow(),
                &audio,
            ));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_excludes_metadata_and_arbitrary_identifiers() {
        let private = r"C:\Users\Secret\song.wav";
        let info = TrackInfo {
            codec: "PCM S16LE".into(),
            backend: "Symphonia",
            channels: 2,
            sample_rate: 48000,
            tags: vec![("Title".into(), private.into())],
            ..Default::default()
        };
        let result = audio_line(&info);
        assert!(
            result.contains("48000") && result.contains("Symphonia") && !result.contains("Secret")
        );
        for value in [
            private,
            "/private/users/audio",
            "tag\nname",
            "a@b",
            &"x".repeat(161),
        ] {
            assert_eq!(label(value), "—");
        }
    }

    #[test]
    fn revision_is_fixed_length_hex_from_matching_package_only() {
        let hash = "f".repeat(40);
        let input = |revision: &str, version: &str| {
            serde_json::json!({"revision":revision,"version":version,"log":"private"}).to_string()
        };
        let ver = env!("CARGO_PKG_VERSION");
        assert_eq!(
            revision(input(&hash, ver).as_bytes()).as_deref(),
            Some(hash.as_str())
        );
        assert!(revision(input(&hash, "other").as_bytes()).is_none());
        assert!(revision(input(&"z".repeat(40), ver).as_bytes()).is_none());
        assert!(revision(input("secret", ver).as_bytes()).is_none());
    }
}
