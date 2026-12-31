//! The form belongs to one playback session. A submitted job owns its input
//! stamps and accepted edits and can finish after the user changes media.
use crate::{
    ExportPanel, ExportTrackRow, MainWindow, VideoPrefs, dialog, files,
    media::video_dec::{StreamInfo, VideoInfo},
    player::Player,
    video_export::{
        Audio, AudioTrack, Caps, ColorMode, Completion, Container, Control, Encoder, Encoding,
        Input, Job, MAX_EXPORT_TRACKS, Request, Sub, SubtitleMode, SubtitleTrack,
    },
    video_tools::{VideoEditHistory, VideoTrimSelection},
};
use anyhow::{Context, Result, ensure};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

fn seconds(us: i64) -> SharedString {
    let ms = us / 1_000;
    format!(
        "{:02}:{:02}.{:03}",
        ms / 60_000,
        (ms / 1_000) % 60,
        ms % 1_000
    )
    .into()
}

fn checked_range(
    duration: i64,
    current_duration: Option<u64>,
    range: Option<(u64, u64)>,
) -> Result<(i64, i64)> {
    ensure!(
        current_duration == u64::try_from(duration).ok(),
        "Video duration changed. Reopen export."
    );
    let (a, b) = range.context("No valid video range")?;
    let (a, b) = (i64::try_from(a)?, i64::try_from(b)?);
    ensure!(a >= 0 && a < b && b <= duration, "Invalid video range");
    Ok((a, b))
}
fn model(items: impl Iterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items.map(SharedString::from).collect::<Vec<_>>(),
    ))
}
fn tracks(list: &[StreamInfo], external: &str) -> ModelRc<SharedString> {
    model(
        std::iter::once("Выберите дорожку".to_string())
            .chain(list.iter().map(|s| {
                format!(
                    "#{}  {}  {} {}{}",
                    s.index,
                    s.codec,
                    s.language,
                    if s.is_default { "★ " } else { "" },
                    if s.is_forced { "Forced" } else { "" }
                )
            }))
            .chain(std::iter::once(external.to_owned())),
    )
}
// Preview only the route of the validated request, not the last manual
// choice. Quick keeps the selected source codec; transcoding uses the same
// container policy as the worker and capability validation.
fn planned_route(req: &Request, streams: &[StreamInfo]) -> Result<String> {
    let audio = if req.audio.is_empty() {
        "без аудио".to_owned()
    } else {
        let codec = if req.encoding.is_none() {
            let [row] = req.audio.as_slice() else {
                anyhow::bail!("Копирование поддерживает одну аудиодорожку");
            };
            let Audio::Embedded(index) = &row.source else {
                anyhow::bail!("Копирование поддерживает только встроенную аудиодорожку");
            };
            streams
                .iter()
                .find(|s| s.index == *index)
                .map(|s| s.codec.as_str())
                .filter(|codec| !codec.is_empty())
                .context("Неизвестный исходный аудиокодек")?
        } else {
            req.container.transcode_audio_codec()
        };
        let codec = if codec.eq_ignore_ascii_case("opus") {
            "Opus".to_owned()
        } else {
            codec.to_ascii_uppercase()
        };
        format!("{codec} · аудио: {}", req.audio.len())
    };
    let soft = req.soft_count();
    let burn = req.subtitles.len() - soft;
    let subtitles = if burn == 0 {
        format!("субтитры: {soft}")
    } else {
        format!("субтитры: {soft} + {burn} в кадре")
    };
    Ok(format!(
        "{} · {audio} · {subtitles}",
        req.container.extension().to_ascii_uppercase()
    ))
}

fn name(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .as_ref()
        .into()
}

fn suggested_destination(source: &Path, extension: &str) -> Result<PathBuf> {
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    for n in 1..=9999 {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = source.with_file_name(format!("{stem}-export{suffix}.{extension}"));
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
    }
    anyhow::bail!("Не удалось подобрать свободное имя файла. Укажите путь вручную.")
}

fn track_index(list: &[StreamInfo], index: Option<usize>) -> Result<i32> {
    match index {
        Some(i) => list
            .iter()
            .position(|a| a.index == i)
            .map(|n| n as i32 + 1)
            .context("Выбранная дорожка изменилась. Откройте экспорт повторно."),
        None => Ok(0),
    }
}

#[derive(Clone)]
struct TrackDraft {
    id: i32,
    source: i32,
    external: Option<Input>,
    offset: String,
    kbps: String,
    burn: bool,
}
impl TrackDraft {
    fn new(id: i32, source: i32) -> Self {
        Self {
            id,
            source,
            external: None,
            offset: "0".into(),
            kbps: "128".into(),
            burn: false,
        }
    }
    fn project(&self, external_choice: i32) -> ExportTrackRow {
        ExportTrackRow {
            key: self.id,
            source: self.source,
            offset: self.offset.clone().into(),
            kbps: self.kbps.clone().into(),
            burn: self.burn,
            external: self.source == external_choice,
            file: self
                .external
                .as_ref()
                .map(|f| name(&f.path))
                .unwrap_or_default(),
        }
    }
}
#[derive(Default)]
struct TrackRows {
    next_id: i32,
    rows: Vec<TrackDraft>,
}
impl TrackRows {
    fn add(&mut self, source: i32) -> Result<()> {
        ensure!(
            self.rows.len() < MAX_EXPORT_TRACKS,
            "Не более восьми дорожек"
        );
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("Слишком много изменений")?;
        self.rows.push(TrackDraft::new(self.next_id, source));
        Ok(())
    }
    fn mutate(&mut self, id: i32, op: &str, value: &str) -> Result<()> {
        let pos = self
            .rows
            .iter()
            .position(|r| r.id == id)
            .context("Дорожка изменилась")?;
        match op {
            "remove" => {
                self.rows.remove(pos);
            }
            "up" if pos > 0 => self.rows.swap(pos, pos - 1),
            "down" if pos + 1 < self.rows.len() => self.rows.swap(pos, pos + 1),
            "up" | "down" => {}
            "source" => self.rows[pos].source = value.parse()?,
            "offset" => self.rows[pos].offset = value.to_owned(),
            "kbps" => self.rows[pos].kbps = value.to_owned(),
            "burn" => self.rows[pos].burn = value == "1",
            _ => anyhow::bail!("Неизвестная команда дорожки"),
        }
        Ok(())
    }
    fn validate_sources(&self, count: usize) -> Result<()> {
        let mut selected = std::collections::BTreeSet::new();
        for row in &self.rows {
            ensure!(
                (1..=count as i32 + 1).contains(&row.source),
                "Выберите дорожку или удалите строку"
            );
            if row.source <= count as i32 {
                ensure!(
                    selected.insert(row.source),
                    "Одна встроенная дорожка выбрана несколько раз"
                );
            }
        }
        Ok(())
    }
    fn external_count(&self, external_choice: i32) -> usize {
        self.rows
            .iter()
            .filter(|row| row.source == external_choice)
            .count()
    }
    fn project(&self, external_choice: i32) -> ModelRc<ExportTrackRow> {
        ModelRc::new(VecModel::from(
            self.rows
                .iter()
                .map(|row| row.project(external_choice))
                .collect::<Vec<_>>(),
        ))
    }
}

fn active_tracks(
    audio: &[StreamInfo],
    subs: &[StreamInfo],
    active_audio: Option<usize>,
    active_sub: Option<usize>,
) -> Result<(Vec<AudioTrack>, Vec<SubtitleTrack>)> {
    let a = match track_index(audio, active_audio)? {
        0 => vec![],
        n => vec![AudioTrack {
            source: Audio::Embedded(audio[n as usize - 1].index),
            offset_ms: 0,
            kbps: 128,
        }],
    };
    let s = match track_index(subs, active_sub)? {
        0 => vec![],
        n => vec![SubtitleTrack {
            source: Sub::Embedded(subs[n as usize - 1].index),
            offset_ms: 0,
            mode: SubtitleMode::Soft,
        }],
    };
    Ok((a, s))
}

/// Manual form preferences are independent of Auto's temporary projection.
/// Track rows and the explicitly chosen destination remain in the Draft.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ManualOptions {
    advanced: bool,
    container: i32,
    encoder: i32,
    width: SharedString,
    height: SharedString,
    kbps: SharedString,
    quality: SharedString,
    preset: i32,
    speed: i32,
    chapters: bool,
    preserve_hdr10: bool,
}
impl ManualOptions {
    fn capture(p: &ExportPanel<'_>) -> Self {
        Self {
            advanced: p.get_advanced(),
            container: p.get_container(),
            encoder: p.get_encoder(),
            width: p.get_width_px(),
            height: p.get_height_px(),
            kbps: p.get_kbps(),
            quality: p.get_quality(),
            preset: p.get_preset(),
            speed: p.get_speed(),
            chapters: p.get_chapters(),
            preserve_hdr10: p.get_preserve_hdr10(),
        }
    }
    fn restore(&self, p: &ExportPanel<'_>) {
        p.set_advanced(self.advanced);
        p.set_container(self.container);
        p.set_encoder(self.encoder);
        p.set_width_px(self.width.clone());
        p.set_height_px(self.height.clone());
        p.set_kbps(self.kbps.clone());
        p.set_quality(self.quality.clone());
        p.set_preset(self.preset);
        p.set_speed(self.speed);
        p.set_chapters(self.chapters);
        p.set_preserve_hdr10(self.preserve_hdr10);
    }
}
#[derive(Default)]
struct ManualMemory {
    active: bool,
    saved: Option<ManualOptions>,
}
impl ManualMemory {
    fn switch(&mut self, manual: bool, current: ManualOptions) -> Option<ManualOptions> {
        if self.active == manual {
            return None;
        }
        self.active = manual;
        if manual {
            self.saved.clone()
        } else {
            self.saved = Some(current);
            None
        }
    }
}

struct Draft {
    session: Arc<AtomicU64>,
    source: Input,
    info: VideoInfo,
    duration: i64,
    audio: Vec<StreamInfo>,
    subs: Vec<StreamInfo>,
    audio_rows: TrackRows,
    manual_memory: ManualMemory,
    subtitle_rows: TrackRows,
    container: Option<Container>,
    encoders: Vec<Encoder>,
    destination: PathBuf,
    destination_explicit: bool,
}

impl Draft {
    fn project_tracks(&self, p: &ExportPanel<'_>) {
        let audio_external = self.audio.len() as i32 + 1;
        let subtitle_external = self.subs.len() as i32 + 1;
        p.set_external_track_count(
            (self.audio_rows.external_count(audio_external)
                + self.subtitle_rows.external_count(subtitle_external)) as i32,
        );
        p.set_audio_rows(self.audio_rows.project(audio_external));
        p.set_subtitle_rows(self.subtitle_rows.project(subtitle_external));
    }
    fn auto_tracks(&self, info: &VideoInfo) -> Result<(Vec<AudioTrack>, Vec<SubtitleTrack>)> {
        ensure!(
            info.external_name.is_none(),
            "Внешние субтитры требуют явного выбора SRT в Дополнительно."
        );
        let (audio, subtitles) =
            active_tracks(&self.audio, &self.subs, info.audio_index, info.sub_index)?;
        self.check_track_compatibility(&audio, &subtitles, true)?;
        Ok((audio, subtitles))
    }
    fn manual_tracks(&self, advanced: bool) -> Result<(Vec<AudioTrack>, Vec<SubtitleTrack>)> {
        self.audio_rows.validate_sources(self.audio.len())?;
        self.subtitle_rows.validate_sources(self.subs.len())?;
        ensure!(
            advanced || (self.audio_rows.rows.len() <= 1 && self.subtitle_rows.rows.len() <= 1),
            "Для нескольких дорожек выберите перекодирование"
        );
        let mut audio = Vec::new();
        let mut subtitles = Vec::new();
        for row in &self.audio_rows.rows {
            let source = if row.source == self.audio.len() as i32 + 1 {
                Audio::External(row.external.clone().context("Укажите внешний аудиофайл")?)
            } else {
                Audio::Embedded(
                    self.audio
                        .get(row.source.checked_sub(1).context("Выберите аудиодорожку")? as usize)
                        .context("Выберите аудиодорожку")?
                        .index,
                )
            };
            audio.push(AudioTrack {
                source,
                offset_ms: row.offset.parse().context("Проверьте сдвиг аудио")?,
                kbps: row.kbps.parse().context("Проверьте битрейт аудио")?,
            });
        }
        for row in &self.subtitle_rows.rows {
            let source = if row.source == self.subs.len() as i32 + 1 {
                Sub::External(row.external.clone().context("Укажите внешний SRT")?)
            } else {
                Sub::Embedded(
                    self.subs
                        .get(row.source.checked_sub(1).context("Выберите субтитры")? as usize)
                        .context("Выберите субтитры")?
                        .index,
                )
            };
            subtitles.push(SubtitleTrack {
                source,
                offset_ms: row.offset.parse().context("Проверьте сдвиг субтитров")?,
                mode: if row.burn {
                    SubtitleMode::Burn
                } else {
                    SubtitleMode::Soft
                },
            });
        }
        self.check_track_compatibility(&audio, &subtitles, advanced)?;
        Ok((audio, subtitles))
    }
    fn check_track_compatibility(
        &self,
        audio: &[AudioTrack],
        subs: &[SubtitleTrack],
        advanced: bool,
    ) -> Result<()> {
        if advanced {
            for row in audio {
                if let Audio::Embedded(index) = &row.source {
                    ensure!(
                        self.audio
                            .iter()
                            .any(|a| a.index == *index && matches!(a.channels, 1 | 2)),
                        "Перекодирование поддерживает только моно или стерео. Выберите совместимую аудиодорожку."
                    );
                }
            }
            for row in subs {
                if let Sub::Embedded(index) = &row.source {
                    ensure!(
                        self.subs
                            .iter()
                            .any(|s| s.index == *index && s.codec == "subrip"),
                        "Для перекодирования доступны только текстовые субтитры SubRip (SRT)."
                    );
                }
            }
        }
        Ok(())
    }

    fn range(&self, panel: &Panel) -> Result<(i64, i64)> {
        let selection = panel.trim.borrow();
        checked_range(self.duration, selection.duration_us(), selection.range())
    }
    fn set_range(&self, p: &ExportPanel<'_>, panel: &Panel) -> Result<()> {
        let (a, b) = self.range(panel)?;
        p.set_start(seconds(a));
        p.set_end(seconds(b));
        p.set_duration_label(seconds(self.duration));
        p.set_selected_label(seconds(b - a));
        p.set_whole_range((a, b) == (0, self.duration));
        Ok(())
    }
    fn options(
        &mut self,
        p: &ExportPanel<'_>,
        caps: &Caps,
        _range: (i64, i64),
    ) -> Result<Container> {
        let c = *caps
            .containers
            .get(p.get_container() as usize)
            .context("Выберите контейнер")?;
        if self.container != Some(c) {
            self.container = Some(c);

            self.encoders = caps
                .verified
                .iter()
                .filter_map(|&(format, e)| (format == c).then_some(e))
                .collect();
            p.set_encoders(model(self.encoders.iter().map(|e| {
                let mode = match e.name() {
                    "hevc_mf" => " · GPU",
                    "h264_mf" => " · CPU",
                    _ => "",
                };
                format!("{} · {}{mode}", e.codec().to_uppercase(), e.name())
            })));
            p.set_encoder(0);
        }
        if !self.destination_explicit {
            self.destination = suggested_destination(&self.source.path, c.extension())?;
        }
        p.set_destination(name(&self.destination));
        let profile = self.encoders.get(p.get_encoder() as usize);
        let tunable = profile.is_some_and(|e| !e.bitrate_only());
        p.set_has_quality(tunable);
        p.set_has_preset(tunable);
        Ok(c)
    }
    // Auto chooses a route before a job is submitted. Never retry a failed
    // worker using another method, and never deselect streams to make copy work.
    fn auto_request(&mut self, ui: &MainWindow, panel: &Panel, caps: &Caps) -> Result<Request> {
        let p = ui.global::<ExportPanel>();
        let range = self.range(panel)?;
        // Auto is a fresh profile every time, independent of the last manual
        // controls. Static metadata cannot prove actual FFprobe Copy safety.
        {
            let player = panel.player.borrow();
            let session = player.video_session().context("Нет видео")?;
            ensure!(
                Arc::ptr_eq(&session.serial, &self.session),
                "Видео изменилось. Откройте экспорт повторно."
            );
            ensure!(
                session.info.external_name.is_none(),
                "Выбраны внешние субтитры. Укажите SRT в разделе Дополнительно, либо явно выберите экспорт без субтитров."
            );
        }
        p.set_advanced(true);
        p.set_preserve_hdr10(false);
        p.set_chapters(false);
        p.set_speed(1);
        p.set_preset(1);
        p.set_width_px(Default::default());
        p.set_height_px(Default::default());
        p.set_quality(Default::default());
        let mut last = anyhow::anyhow!("No compatible verified video encoder");
        let candidates: Vec<usize> = if self.destination_explicit {
            let ext = self
                .destination
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            vec![
                caps.containers
                    .iter()
                    .position(|c| c.extension().eq_ignore_ascii_case(ext))
                    .context(
                        "Формат имени файла не поддерживается. Укажите другое имя или контейнер.",
                    )?,
            ]
        } else {
            let preferred = caps
                .containers
                .iter()
                .position(|c| *c == Container::Mp4)
                .unwrap_or(0);
            std::iter::once(preferred)
                .chain((0..caps.containers.len()).filter(|&i| i != preferred))
                .collect()
        };
        for index in candidates {
            if index >= caps.containers.len() {
                continue;
            }
            p.set_container(index as i32);
            self.options(&p, caps, range)?;
            let mut candidates: Vec<usize> = (0..self.encoders.len()).collect();
            candidates.sort_by_key(|&i| match self.encoders[i] {
                Encoder::Avc => 0,
                Encoder::NvH264 => 1,
                _ => 2,
            });
            for encoder_index in candidates {
                p.set_encoder(encoder_index as i32);
                if self.encoders[encoder_index].bitrate_only() {
                    let pixels = u64::from(self.info.width) * u64::from(self.info.height);
                    let bitrate =
                        (pixels.saturating_mul(8_000) / (1920 * 1080)).clamp(2_000, 50_000);
                    p.set_quality(Default::default());
                    p.set_kbps(bitrate.to_string().into());
                } else {
                    p.set_quality("21".into());
                }
                match self.request(ui, panel, caps) {
                    Ok(request) => return Ok(request),
                    Err(error) => last = error,
                }
            }
        }
        Err(last.context("Не удалось выбрать безопасный способ экспорта. Проверьте параметры в разделе Дополнительно."))
    }

    fn request(&mut self, ui: &MainWindow, panel: &Panel, caps: &Caps) -> Result<Request> {
        let p = ui.global::<ExportPanel>();
        let (start, end) = self.range(panel)?;
        let container = self.options(&p, caps, (start, end))?;
        ensure!(
            !ui.get_audio_export_exporting(),
            "Дождитесь окончания экспорта аудио"
        );
        ensure!(!panel.switching.running(), "Дождитесь смены дорожки");
        ensure!(
            !ui.get_video_crop_open(),
            "Примените или отмените кадрирование"
        );
        ensure!(
            panel
                .player
                .borrow()
                .video_session()
                .is_some_and(|s| Arc::ptr_eq(&s.serial, &self.session)
                    && s.info.video_index == self.info.video_index
                    && s.info.duration_us == Some(self.duration as u64)
                    && s.info.source_version == Some(self.source.version)),
            "Видео изменилось. Откройте экспорт заново."
        );
        self.source.version.verify(&self.source.path)?;
        let advanced = p.get_advanced();
        let encoding = if advanced {
            let encoder = *self
                .encoders
                .get(p.get_encoder() as usize)
                .context("Нет проверенного кодировщика для контейнера")?;
            let (w, h) = (p.get_width_px(), p.get_height_px());
            let size = if w.is_empty() && h.is_empty() {
                None
            } else {
                Some((
                    w.parse().context("Укажите ширину")?,
                    h.parse().context("Укажите высоту")?,
                ))
            };
            let quality = if p.get_has_quality() && !p.get_quality().is_empty() {
                Some(p.get_quality().parse().context("Укажите качество")?)
            } else {
                None
            };
            Some(Encoding {
                encoder,
                size,
                quality,
                kbps: if quality.is_some() {
                    0
                } else {
                    p.get_kbps().parse().context("Укажите битрейт")?
                },
                preset: if p.get_has_preset() {
                    p.get_preset() as u8
                } else {
                    1
                },
            })
        } else {
            None
        };
        let (audio, subtitles) = if p.get_manual() {
            self.manual_tracks(advanced)?
        } else {
            let session_info = panel
                .player
                .borrow()
                .video_session()
                .context("Нет видео")?
                .info
                .clone();
            self.auto_tracks(&session_info)?
        };
        let color_mode = if p.get_manual() && p.get_preserve_hdr10() {
            ensure!(
                advanced && caps.preserve_hdr10_available(),
                "HDR10 ещё не подтверждён для этого кодировщика"
            );
            ColorMode::PreserveHdr10
        } else {
            ColorMode::Sdr
        };
        let rate = if advanced {
            *[0.5, 1.0, 1.5, 2.0]
                .get(p.get_speed() as usize)
                .context("Выберите скорость")?
        } else {
            1.
        };
        let r = Request {
            id: panel.id.get().wrapping_add(1),
            source: self.source.clone(),
            video: self.info.video_index,
            origin: self.info.origin_us,
            duration: self.duration,
            start,
            end,
            edits: panel.history.borrow().current().clone(),
            container,
            encoding,
            rate,
            audio,
            subtitles,
            color_mode,
            chapters: p.get_chapters(),
            destination: self.destination.clone(),
        };
        let v = &self.info;
        caps.eligible(&r, v.width, v.height, v.rotation_deg)?;
        if advanced && color_mode == ColorMode::Sdr {
            ensure!(
                v.bit_depth <= 8
                    && (matches!(v.pix_fmt.as_str(), "yuv420p" | "yuv444p")
                        || (cfg!(all(windows, feature = "windows-system-codecs"))
                            && v.pix_fmt == "nv12"
                            && matches!(v.vcodec.as_str(), "h264" | "hevc")))
                    && !matches!(v.transfer.as_str(), "arib-std-b67" | "smpte2084"),
                "Для этого источника доступно только копирование. Перекодирование требует SDR YUV 8 бит."
            );
        } else if !advanced {
            ensure!(
                container.video_copy(&v.vcodec),
                "Выберите совместимый контейнер или перекодирование"
            );
            for row in &r.audio {
                if let Audio::Embedded(i) = &row.source {
                    ensure!(
                        self.audio
                            .iter()
                            .any(|a| a.index == *i && container.audio_copy(&a.codec)),
                        "Аудиодорожка несовместима с контейнером"
                    );
                }
            }
            for row in &r.subtitles {
                if let Sub::Embedded(i) = &row.source {
                    ensure!(
                        self.subs
                            .iter()
                            .any(|a| a.index == *i && container.sub_copy(&a.codec)),
                        "Субтитры несовместимы с контейнером"
                    );
                }
            }
            if !r.whole() {
                ensure!(
                    v.vcodec == "h264" && v.container.starts_with("mov,"),
                    "Для этой обрезки нужно перекодирование"
                );
            }
        }
        Ok(r)
    }
}

pub struct Panel {
    ui: slint::Weak<MainWindow>,
    player: Rc<RefCell<Player>>,
    prefs: Rc<RefCell<VideoPrefs>>,
    history: Rc<RefCell<VideoEditHistory>>,
    switching: Rc<Timer>,
    trim: Rc<RefCell<VideoTrimSelection>>,
    draft: RefCell<Option<Draft>>,
    caps: RefCell<Option<Arc<Caps>>>,
    timer: Timer,
    job: RefCell<Option<Job>>,
    id: Cell<u64>,
    closing: Cell<bool>,
    published: RefCell<Option<PathBuf>>,
}
impl Panel {
    fn initialize(&self, ui: &MainWindow) -> Result<()> {
        let p = ui.global::<ExportPanel>();
        ensure!(!self.switching.running(), "Дождитесь смены дорожки");
        let player = self.player.borrow();
        let s = player.video_session().context("Откройте видео")?;
        if let Some(d) = self.draft.borrow().as_ref().filter(|d| {
            Arc::ptr_eq(&s.serial, &d.session)
                && s.info.video_index == d.info.video_index
                && s.info.duration_us == Some(d.duration as u64)
                && s.info.source_version == Some(d.source.version)
        }) {
            d.set_range(&p, self)?;
            d.project_tracks(&p);
            return Ok(());
        }
        let info = s.info.clone();
        let duration = i64::try_from(
            info.duration_us
                .filter(|&d| d > 0)
                .context("Неизвестна длительность видео")?,
        )?;
        let path = std::path::absolute(
            self.prefs
                .borrow()
                .path
                .as_ref()
                .context("Нет пути видео")?,
        )?;
        let source = Input {
            version: info
                .source_version
                .context("Откройте видео заново для проверки файла")?,
            path,
        };
        let destination = suggested_destination(&source.path, "mp4")?;
        let audio = s.streams.audio.clone();
        let subs = s.streams.subs.clone();
        p.set_audio_tracks(tracks(&audio, "Заменить из файла…"));
        p.set_subtitles(tracks(&subs, "Внешний SRT…"));
        let mut audio_rows = TrackRows::default();
        let mut subtitle_rows = TrackRows::default();
        if let n @ 1..=i32::MAX = track_index(&audio, info.audio_index)? {
            audio_rows.add(n)?;
        }
        if let n @ 1..=i32::MAX = track_index(&subs, info.sub_index)? {
            subtitle_rows.add(n)?;
        }
        p.set_preserve_hdr10(false);
        p.set_chapters(false);
        p.set_container(0);
        p.set_advanced(false);
        p.set_manual(false);
        p.set_speed(1);
        p.set_preset(1);
        p.set_kbps("4000".into());
        p.set_width_px(Default::default());
        p.set_height_px(Default::default());
        p.set_quality(Default::default());
        let d = Draft {
            session: s.serial.clone(),
            source,
            info,
            duration,
            audio,
            subs,
            audio_rows,
            manual_memory: ManualMemory::default(),
            subtitle_rows,
            container: None,
            encoders: Vec::new(),
            destination,
            destination_explicit: false,
        };
        d.set_range(&p, self)?;
        d.project_tracks(&p);
        self.draft.replace(Some(d));
        Ok(())
    }
    fn refresh(&self, ui: &MainWindow) -> Result<Request> {
        let p = ui.global::<ExportPanel>();
        p.set_can_start(false);
        p.set_method_label(Default::default());
        p.set_summary(Default::default());
        let caps = self.caps.borrow();
        let caps = caps.as_ref().context("Дождитесь проверки FFmpeg")?;
        p.set_hdr10_available(caps.preserve_hdr10_available());
        let mut draft = self.draft.borrow_mut();
        let d = draft.as_mut().context("Откройте экспорт заново")?;
        d.set_range(&p, self)?;
        if let Some(saved) = d
            .manual_memory
            .switch(p.get_manual(), ManualOptions::capture(&p))
        {
            saved.restore(&p);
            // Container choice can rebuild the encoder model and select index
            // zero. Restore the exact previous manual encoder after that.
            let range = d.range(self)?;
            d.options(&p, caps, range)?;
            saved.restore(&p);
        }
        let req = if p.get_manual() {
            d.request(ui, self, caps)?
        } else {
            d.auto_request(ui, self, caps)?
        };
        let method = if req.encoding.is_none() {
            "Копирование без перекодирования"
        } else if req.color_mode == ColorMode::PreserveHdr10 {
            "HDR10 без тонмаппинга"
        } else {
            "Точный экспорт с перекодированием"
        };
        let route = planned_route(&req, &d.audio)?;
        p.set_method_label(format!("{route} · {method}").into());
        let mut summary = vec![route, seconds(req.output_us()).to_string()];
        for row in &req.audio {
            match &row.source {
                Audio::Embedded(i) => {
                    if let Some(a) = d.audio.iter().find(|a| a.index == *i) {
                        summary.push(format!("Аудио #{} {}", a.index, a.language));
                    }
                }
                Audio::External(input) => summary.push(format!("Аудио {}", name(&input.path))),
            }
        }
        if req.audio.len() < d.audio.len() || req.subtitles.len() < d.subs.len() {
            summary.push("Невыбранные дорожки не включены.".into());
        }
        if req.encoding.is_none() {
            summary.push(if req.whole() {
                "Без перекодирования, весь файл"
            } else {
                "Точные границы IDR проверяются перед записью. При несовпадении экспорт остановится."
            }.to_owned());
        } else {
            let e = &req.edits;
            let c = e.color;
            let q = crate::video_tools::combined_quarters(d.info.rotation_deg, e.quarter_turns);
            if q != 0 {
                summary.push(format!("Поворот {}°", u32::from(q) * 90));
            }
            for (active, label) in [
                (e.crop.is_some(), "Кадрирование"),
                (e.flip_h, "Отражение по горизонтали"),
                (e.flip_v, "Отражение по вертикали"),
                (e.aspect != Default::default(), "Формат кадра"),
                (c.brightness != 0., "Яркость"),
                (c.contrast != 1., "Контраст"),
                (c.saturation != 1., "Насыщенность"),
                (c.gamma != 1., "Гамма"),
                (c.exposure != 0., "Экспозиция"),
                (c.shadows != 0., "Тени"),
                (c.highlights != 0., "Света"),
                (c.temperature != 0., "Температура"),
                (c.tint != 0., "Оттенок"),
                (c.vignette != 0., "Виньетка"),
                (c.filter != 0., "Сепия"),
            ] {
                if active {
                    summary.push(label.to_owned());
                }
            }
            summary.push(
                if c.is_neutral() {
                    "Без цветокоррекции"
                } else {
                    "SDR в RGB, цвет может отличаться от экрана"
                }
                .to_owned(),
            );
        }
        p.set_summary(summary.join(" · ").into());
        p.set_notice(Default::default());
        p.set_can_start(true);
        Ok(req)
    }
    fn start(
        self: &Rc<Self>,
        ui: &MainWindow,
        total: i64,
        pick: i32,
        work: impl FnOnce(&Control) -> Result<Completion> + Send + 'static,
    ) -> Result<()> {
        ensure!(self.job.borrow().is_none(), "Задание уже выполняется");
        let id = self.id.get().wrapping_add(1);
        let job = Job::spawn(id, work)?;
        self.id.set(id);
        self.job.replace(Some(job));
        let p = ui.global::<ExportPanel>();
        p.set_busy(true);
        p.set_probing(total == 0);
        p.set_choosing(pick >= 0);
        p.set_progress(0.);
        p.set_notice(Default::default());
        p.set_can_start(false);
        p.set_method_label(Default::default());
        let weak = Rc::downgrade(self);
        self.timer
            .start(TimerMode::Repeated, Duration::from_millis(100), move || {
                let Some(this) = weak.upgrade() else { return };
                let Some(ui) = this.ui.upgrade() else { return };
                let p = ui.global::<ExportPanel>();
                {
                    let jobs = this.job.borrow();
                    let Some(job) = jobs.as_ref() else { return };
                    if !job.done() {
                        if total > 0 {
                            p.set_progress((job.progress_us() as f32 / total as f32).min(0.99));
                        }
                        return;
                    }
                }
                this.timer.stop();
                let Some(job) = this.job.take() else { return };
                let (completed, result) = job.finish();
                if completed != this.id.get() {
                    return;
                }
                p.set_busy(false);
                p.set_probing(false);
                p.set_choosing(false);
                p.set_close_prompt(false);
                if let Err(e) = result.and_then(|out| this.complete(&ui, out, pick)) {
                    tracing::warn!(target:"export",job=id,error=%format!("{e:#}"),"video job");
                    let _ = this.refresh(&ui);
                    error(&ui, e);
                    p.set_failed(!p.get_opened());
                }
                if this.closing.replace(false) {
                    ui.invoke_close_requested();
                }
            });
        Ok(())
    }
    fn complete(&self, ui: &MainWindow, out: Completion, pick: i32) -> Result<()> {
        let p = ui.global::<ExportPanel>();
        match out {
            Completion::Ready(caps) => {
                p.set_containers(model(
                    caps.containers.iter().map(|c| c.extension().to_uppercase()),
                ));
                tracing::info!(target:"export", verified=?caps.verified, "capabilities ready");
                self.caps.replace(Some(Arc::new(*caps)));
            }
            Completion::Published(path) => {
                p.set_progress(1.);
                p.set_published(true);
                p.set_notice("Готово".into());
                self.published.replace(Some(path));
                return Ok(());
            }
            Completion::Destination(path) => {
                let mut draft = self.draft.borrow_mut();
                let d = draft.as_mut().context("Нет видео")?;
                d.destination = path;
                d.destination_explicit = true;
                p.set_destination(name(&d.destination));
            }
            Completion::Selected(input) => {
                let mut draft = self.draft.borrow_mut();
                let d = draft.as_mut().context("Нет видео")?;
                ensure!(pick >= 2, "Неверная дорожка");
                let rows = if pick % 2 == 0 {
                    &mut d.audio_rows
                } else {
                    &mut d.subtitle_rows
                };
                let row = rows
                    .rows
                    .iter_mut()
                    .find(|row| row.id == pick / 2)
                    .context("Дорожка изменилась")?;
                row.external = Some(input);
                d.project_tracks(&p);
            }
            Completion::Dismissed => {}
        }
        self.refresh(ui).map(|_| ())
    }
    fn open(self: &Rc<Self>, ui: &MainWindow) -> Result<()> {
        let p = ui.global::<ExportPanel>();
        p.set_opened(true);
        if p.get_busy() || p.get_published() || p.get_failed() {
            p.set_failed(false);
            return Ok(());
        }
        p.set_can_start(false);
        p.set_method_label(Default::default());
        self.initialize(ui)?;
        if self.caps.borrow().is_none() {
            self.start(ui, 0, -1, |ctl| {
                Ok(Completion::Ready(Box::new(Caps::discover(ctl)?)))
            })
        } else {
            self.refresh(ui).map(|_| ())
        }
    }
    fn toggle_manual(&self, ui: &MainWindow) -> Result<()> {
        let p = ui.global::<ExportPanel>();
        ensure!(!p.get_busy(), "Экспорт занят");
        if p.get_manual()
            && let Some(d) = self.draft.borrow_mut().as_mut()
        {
            let _ = d.manual_memory.switch(false, ManualOptions::capture(&p));
        }
        p.set_manual(!p.get_manual());
        self.refresh(ui).map(|_| ())
    }

    fn track_action(
        &self,
        ui: &MainWindow,
        kind: i32,
        id: i32,
        op: &str,
        value: &str,
    ) -> Result<()> {
        let p = ui.global::<ExportPanel>();
        ensure!(
            p.get_manual() && !p.get_busy(),
            "Дополнительные параметры недоступны"
        );
        {
            let mut draft = self.draft.borrow_mut();
            let d = draft.as_mut().context("Нет видео")?;
            let (rows, count) = match kind {
                0 => (&mut d.audio_rows, d.audio.len()),
                1 => (&mut d.subtitle_rows, d.subs.len()),
                _ => anyhow::bail!("Неверная дорожка"),
            };
            if op == "add" {
                let choice = (1..=count as i32)
                    .find(|n| !rows.rows.iter().any(|r| r.source == *n))
                    .unwrap_or(0);
                rows.add(choice)?;
            } else {
                if op == "source" {
                    let source = value.parse::<i32>()?;
                    ensure!((0..=count as i32 + 1).contains(&source), "Неверная дорожка");
                }
                rows.mutate(id, op, value)?;
            }
            // Text edits retain focus; only structural and discrete choices
            // replace the projected model.
            if !matches!(op, "offset" | "kbps") {
                d.project_tracks(&p);
            }
        }
        self.refresh(ui).map(|_| ())
    }

    fn pick(self: &Rc<Self>, ui: &MainWindow, kind: i32, id: i32) -> Result<()> {
        ensure!((0..=2).contains(&kind), "Неверная дорожка");
        let (suggestion, ext, pick) = {
            let draft = self.draft.borrow();
            let d = draft.as_ref().context("Нет видео")?;
            d.project_tracks(&ui.global::<ExportPanel>());
            if kind == 0 {
                (
                    name(&d.destination).to_string(),
                    d.container.context("Выберите контейнер")?.extension(),
                    0,
                )
            } else {
                let (rows, count) = if kind == 1 {
                    (&d.audio_rows, d.audio.len())
                } else {
                    (&d.subtitle_rows, d.subs.len())
                };
                ensure!(
                    rows.rows
                        .iter()
                        .any(|r| r.id == id && r.source == count as i32 + 1),
                    "Выберите внешнюю дорожку"
                );
                (
                    String::new(),
                    "",
                    id.checked_mul(2)
                        .and_then(|v| v.checked_add(i32::from(kind == 2)))
                        .context("Неверная дорожка")?,
                )
            }
        };
        self.start(ui, 0, pick, move |_| {
            let path = match kind {
                0 => dialog::save_file("Экспорт видео", &[("Видео", &[ext])], &suggestion),
                1 => dialog::pick_file(
                    "Выбрать аудио",
                    &[("Аудио", &["wav", "flac", "mp3", "ogg", "m4a", "aac"])],
                ),
                _ => dialog::pick_file("Субтитры", &[("SubRip", &["srt"])]),
            };
            match path {
                None => Ok(Completion::Dismissed),
                Some(path) if kind == 0 => Ok(Completion::Destination(path)),
                Some(path) => Ok(Completion::Selected(Input::read(path)?)),
            }
        })
    }

    fn submit(self: &Rc<Self>, ui: &MainWindow) -> Result<()> {
        let req = self.refresh(ui)?;
        let caps = self.caps.borrow().clone().context("FFmpeg недоступен")?;

        tracing::info!(target:"export",job=req.id,video=req.video,start=req.start,end=req.end,?req.encoding,?req.container,"submitted");
        self.start(ui, req.output_us(), -1, move |ctl| {
            caps.run(&req, ctl)?;
            Ok(Completion::Published(req.destination))
        })
    }
    fn cancel(&self, ui: &MainWindow) {
        if let Some(job) = self.job.borrow().as_ref() {
            job.cancel();
            ui.global::<ExportPanel>()
                .set_notice("Останавливаем экспорт…".into());
        }
    }
    pub fn shutdown(&self) {
        self.timer.stop();
        drop(self.job.take());
    }
}

fn error(ui: &MainWindow, e: anyhow::Error) {
    let p = ui.global::<ExportPanel>();
    p.set_notice(format!("{e:#}").into());
    p.set_summary(Default::default());
}

pub fn install(
    ui: &MainWindow,
    player: Rc<RefCell<Player>>,
    prefs: Rc<RefCell<VideoPrefs>>,
    history: Rc<RefCell<VideoEditHistory>>,
    switching: Rc<Timer>,
    trim: Rc<RefCell<VideoTrimSelection>>,
) -> Rc<Panel> {
    let this = Rc::new(Panel {
        ui: ui.as_weak(),
        player,
        prefs,
        history,
        switching,
        trim,
        draft: RefCell::default(),
        caps: RefCell::default(),
        timer: Timer::default(),
        job: RefCell::default(),
        id: Cell::default(),
        closing: Cell::default(),
        published: RefCell::default(),
    });
    let p = ui.global::<ExportPanel>();
    let x = this.clone();
    p.on_open_panel(move || {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.open(&ui)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_change(move || {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.refresh(&ui)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_pick(move |kind| {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.pick(&ui, kind, 0)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_manual_toggle(move || {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.toggle_manual(&ui)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_track_action(move |kind, id, op, value| {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.track_action(&ui, kind, id, &op, &value)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_track_pick(move |kind, id| {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.pick(&ui, kind + 1, id)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_submit(move || {
        if let Some(ui) = x.ui.upgrade()
            && let Err(e) = x.submit(&ui)
        {
            error(&ui, e);
        }
    });
    let x = this.clone();
    p.on_dismiss(move || {
        if let Some(ui) = x.ui.upgrade() {
            let p = ui.global::<ExportPanel>();
            p.set_opened(false);
            p.set_published(false);
            p.set_failed(false);
        }
    });
    let x = this.clone();
    p.on_cancel(move || {
        if let Some(ui) = x.ui.upgrade() {
            x.cancel(&ui);
        }
    });
    let x = this.clone();
    p.on_confirm_close(move |yes| {
        if let Some(ui) = x.ui.upgrade() {
            ui.global::<ExportPanel>().set_close_prompt(false);
            if yes {
                x.closing.set(true);
                x.cancel(&ui);
            }
        }
    });
    let x = this.clone();
    p.on_reveal(move || {
        if let Some(path) = x.published.borrow().clone() {
            let _ = std::thread::Builder::new().spawn(move || files::show_in_file_manager(&path));
        }
    });
    this
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stub_track(index: usize) -> StreamInfo {
        StreamInfo {
            index,
            title: String::new(),
            language: "eng".into(),
            codec: "aac".into(),
            sample_rate: 48_000,
            channels: 2,
            layout: "stereo".into(),
            bitrate_bps: None,
            is_default: false,
            is_forced: false,
        }
    }
    #[test]
    fn effective_route_discloses_codec_without_counting_burn_as_soft() {
        let source = std::env::current_exe().unwrap();
        let mut req = Request {
            id: 1,
            source: Input::read(source.clone()).unwrap(),
            video: 0,
            origin: 0,
            duration: 4_000_000,
            start: 0,
            end: 4_000_000,
            edits: Default::default(),
            container: Container::Mp4,
            encoding: None,
            rate: 1.,
            audio: Vec::new(),
            subtitles: Vec::new(),
            color_mode: ColorMode::Sdr,
            chapters: false,
            destination: source.with_extension("out.mp4"),
        };
        let mut stream = stub_track(9);
        stream.codec = "flac".into();
        let streams = [stream, stub_track(12)];
        assert_eq!(
            planned_route(&req, &streams).unwrap(),
            "MP4 · без аудио · субтитры: 0"
        );
        let (audio, subtitles) = active_tracks(&streams, &streams, Some(9), Some(12)).unwrap();
        req.audio = audio;
        req.subtitles = subtitles;
        req.container = Container::Mkv;
        assert_eq!(
            planned_route(&req, &streams).unwrap(),
            "MKV · FLAC · аудио: 1 · субтитры: 1"
        );
        assert!(planned_route(&req, &[]).is_err());
        req.encoding = Some(Encoding {
            encoder: Encoder::Avc,
            kbps: 0,
            quality: Some(21),
            preset: 1,
            size: None,
        });
        req.audio.push(AudioTrack {
            source: Audio::Embedded(12),
            offset_ms: 100,
            kbps: 128,
        });
        req.subtitles.push(SubtitleTrack {
            source: Sub::Embedded(9),
            offset_ms: 0,
            mode: SubtitleMode::Burn,
        });
        for (container, expected) in [
            (Container::Mp4, "MP4 · AAC"),
            (Container::Mkv, "MKV · Opus"),
            (Container::Webm, "WEBM · Opus"),
        ] {
            req.container = container;
            assert_eq!(
                planned_route(&req, &streams).unwrap(),
                format!("{expected} · аудио: 2 · субтитры: 1 + 1 в кадре")
            );
        }
        req.audio.clear();
        assert_eq!(
            planned_route(&req, &streams).unwrap(),
            "WEBM · без аудио · субтитры: 1 + 1 в кадре"
        );
    }

    #[test]
    fn measured_external_rows_track_selection_not_file_presence_or_order() {
        let mut rows = TrackRows::default();
        rows.add(1).unwrap();
        rows.add(3).unwrap();
        rows.add(3).unwrap();
        let id = rows.rows[1].id;
        assert_eq!(rows.external_count(3), 2);
        assert!(rows.rows[1].external.is_none());
        rows.mutate(id, "up", "").unwrap();
        assert_eq!(rows.external_count(3), 2);
        rows.mutate(id, "source", "2").unwrap();
        assert_eq!(rows.external_count(3), 1);
        rows.mutate(id, "remove", "").unwrap();
        assert_eq!(rows.external_count(3), 1);
    }

    #[test]
    fn manual_snapshot_survives_auto_projection_and_ordered_rows() {
        let manual = ManualOptions {
            advanced: false,
            container: 2,
            encoder: 3,
            width: "1280".into(),
            height: "720".into(),
            kbps: "12345".into(),
            quality: "19".into(),
            preset: 2,
            speed: 3,
            chapters: true,
            preserve_hdr10: true,
        };
        let mut rows = TrackRows::default();
        rows.add(2).unwrap();
        let id = rows.rows[0].id;
        rows.mutate(id, "offset", "250").unwrap();
        rows.mutate(id, "kbps", "192").unwrap();
        rows.mutate(id, "burn", "1").unwrap();
        let mut memory = ManualMemory::default();
        assert!(memory.switch(true, manual.clone()).is_none());
        assert!(memory.switch(false, manual.clone()).is_none());
        let ephemeral_auto = ManualOptions {
            advanced: true,
            container: 0,
            encoder: 0,
            width: Default::default(),
            height: Default::default(),
            kbps: "8000".into(),
            quality: Default::default(),
            preset: 1,
            speed: 1,
            chapters: false,
            preserve_hdr10: false,
        };
        assert_eq!(memory.switch(true, ephemeral_auto.clone()), Some(manual));
        let list = [stub_track(9), stub_track(12)];
        let (audio, subtitles) = active_tracks(&list, &list, Some(9), Some(12)).unwrap();
        assert!(matches!(audio[0].source, Audio::Embedded(9)));
        assert_eq!(audio[0].kbps, 128);
        assert!(matches!(subtitles[0].source, Sub::Embedded(12)));
        assert_eq!(subtitles[0].mode, SubtitleMode::Soft);
        assert_eq!(rows.rows[0].source, 2);
        assert_eq!(rows.rows[0].offset, "250");
        assert_eq!(rows.rows[0].kbps, "192");
        assert!(rows.rows[0].burn);
    }

    #[test]
    fn auto_uses_only_current_active_embedded_tracks_not_manual_rows() {
        let mut manual = TrackRows::default();
        manual.add(1).unwrap();
        manual.add(1).unwrap();
        assert!(manual.validate_sources(2).is_err());
        let list = [stub_track(9), stub_track(12)];
        let (audio, subtitles) = active_tracks(&list, &list, Some(12), Some(9)).unwrap();
        assert_eq!(audio.len(), 1);
        assert!(matches!(audio[0].source, Audio::Embedded(12)));
        assert_eq!(audio[0].offset_ms, 0);
        assert_eq!(audio[0].kbps, 128);
        assert!(matches!(subtitles[0].source, Sub::Embedded(9)));
        assert_eq!(subtitles[0].mode, SubtitleMode::Soft);
        assert!(active_tracks(&list, &list, Some(1), None).is_err());
    }
    #[test]
    fn manual_rows_preserve_exact_identity_order_and_bounds() {
        let mut rows = TrackRows::default();
        for n in 1..=8 {
            rows.add(n).unwrap();
        }
        assert!(rows.add(9).is_err());
        let id = rows.rows[2].id;
        rows.mutate(id, "up", "").unwrap();
        assert_eq!(rows.rows[1].id, id);
        rows.mutate(id, "offset", "-250").unwrap();
        assert_eq!(rows.rows[1].offset, "-250");
        rows.mutate(id, "remove", "").unwrap();
        assert!(!rows.rows.iter().any(|r| r.id == id));
        assert!(rows.mutate(id, "source", "1").is_err());
        assert!(rows.add(9).is_ok());
    }
    #[test]
    fn default_destination_is_new_and_container_specific() {
        let dir = crate::files::test_dir();
        let source = dir.join("clip.mp4");
        let first = suggested_destination(&source, "mp4").unwrap();
        std::fs::write(&first, b"existing").unwrap();
        let second = suggested_destination(&source, "mp4").unwrap();
        assert_eq!(second, dir.join("clip-export-2.mp4"));
        assert_eq!(std::fs::read(&first).unwrap(), b"existing");
        assert_eq!(
            suggested_destination(&source, "mkv").unwrap(),
            dir.join("clip-export.mkv")
        );
        std::fs::remove_file(first).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn missing_selected_track_is_not_silently_discarded() {
        assert_eq!(track_index(&[], None).unwrap(), 0);
        assert!(track_index(&[], Some(5)).is_err());
    }
    #[test]
    fn exact_range_snapshot_does_not_round_to_display() {
        let saved =
            checked_range(10_000_123, Some(10_000_123), Some((1_023_456, 8_123_456))).unwrap();
        assert_eq!(saved, (1_023_456, 8_123_456));
        assert_eq!(seconds(saved.0), "00:01.023");
        let later = checked_range(10_000_123, Some(10_000_123), Some((0, 10_000_123))).unwrap();
        assert_ne!(saved, later);
        assert!(checked_range(10, Some(11), Some((0, 10))).is_err());
        assert!(checked_range(10, Some(10), Some((5, 11))).is_err());
        assert!(checked_range(10, None, None).is_err());
    }
}
