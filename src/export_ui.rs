//! The form belongs to one playback session. A submitted job owns its input
//! stamps and accepted edits and can finish after the user changes media.
use crate::{
    ExportPanel, MainWindow, VideoPrefs, dialog, files,
    media::video_dec::{StreamInfo, VideoInfo},
    player::Player,
    video_export::{
        Audio, Caps, Completion, Container, Control, Encoder, Encoding, Input, Job, Request, Sub,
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
        std::iter::once("Не включать".to_string())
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

struct Draft {
    session: Arc<AtomicU64>,
    source: Input,
    info: VideoInfo,
    duration: i64,
    audio: Vec<StreamInfo>,
    subs: Vec<StreamInfo>,
    external_audio: Option<Input>,
    external_sub: Option<Input>,
    container: Option<Container>,
    encoders: Vec<Encoder>,
    destination: PathBuf,
    destination_explicit: bool,
}

impl Draft {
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
        range: (i64, i64),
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
        p.set_external_audio(p.get_audio() as usize == self.audio.len() + 1);
        p.set_external_sub(p.get_sub() as usize == self.subs.len() + 1);
        if p.get_sub() == 0 || !p.get_advanced() {
            p.set_burn(false);
        }
        if p.get_advanced() || c != Container::Mkv || range != (0, self.duration) {
            p.set_chapters(false);
        }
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
            p.set_audio(track_index(&self.audio, session.info.audio_index)?);
            p.set_sub(track_index(&self.subs, session.info.sub_index)?);
        }
        p.set_advanced(true);
        p.set_burn(false);
        p.set_chapters(false);
        p.set_speed(1);
        p.set_preset(1);
        p.set_width_px(Default::default());
        p.set_height_px(Default::default());
        p.set_audio_delay("0".into());
        p.set_sub_delay("0".into());
        p.set_audio_kbps("128".into());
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
        let audio = if p.get_audio() == 0 {
            Audio::None
        } else if p.get_external_audio() {
            ensure!(advanced, "Для замены звука выберите расширенный экспорт");
            Audio::External(
                self.external_audio
                    .clone()
                    .context("Выберите файл замены")?,
            )
        } else {
            Audio::Embedded(
                self.audio
                    .get(p.get_audio() as usize - 1)
                    .context("Выберите дорожку")?
                    .index,
            )
        };
        let sub = if p.get_sub() == 0 {
            Sub::None
        } else if p.get_external_sub() {
            ensure!(advanced, "Для внешнего SRT выберите расширенный экспорт");
            Sub::External(self.external_sub.clone().context("Выберите файл SRT")?)
        } else {
            let s = self
                .subs
                .get(p.get_sub() as usize - 1)
                .context("Выберите субтитры")?;
            ensure!(
                !advanced || s.codec == "subrip",
                "При перекодировании поддерживается только SubRip"
            );
            Sub::Embedded(s.index)
        };
        let with_audio = advanced && p.get_audio() != 0;
        if advanced && let Audio::Embedded(index) = &audio {
            ensure!(
                self.audio
                    .iter()
                    .any(|a| a.index == *index && matches!(a.channels, 1 | 2)),
                "Перекодирование поддерживает только моно или стерео. Выберите совместимую звуковую дорожку в Дополнительно."
            );
        }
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
            sub,
            burn: p.get_burn(),
            chapters: p.get_chapters(),
            destination: self.destination.clone(),
            audio_ms: if with_audio {
                p.get_audio_delay().parse().context("Укажите сдвиг звука")?
            } else {
                0
            },
            audio_kbps: if with_audio {
                p.get_audio_kbps()
                    .parse()
                    .context("Укажите битрейт звука")?
            } else {
                128
            },
            sub_ms: if advanced && p.get_sub() != 0 {
                p.get_sub_delay()
                    .parse()
                    .context("Укажите сдвиг субтитров")?
            } else {
                0
            },
        };
        let v = &self.info;
        caps.eligible(&r, v.width, v.height, v.rotation_deg)?;
        if advanced {
            ensure!(
                v.bit_depth <= 8
                    && (matches!(v.pix_fmt.as_str(), "yuv420p" | "yuv444p")
                        || (cfg!(all(windows, feature = "windows-system-codecs"))
                            && v.pix_fmt == "nv12"
                            && matches!(v.vcodec.as_str(), "h264" | "hevc")))
                    && !matches!(v.transfer.as_str(), "arib-std-b67" | "smpte2084"),
                "Для этого источника доступно только копирование. Перекодирование требует SDR YUV 8 бит."
            );
        } else {
            ensure!(
                container.video_copy(&v.vcodec),
                "Выберите совместимый контейнер или перекодирование"
            );
            if let Audio::Embedded(i) = r.audio {
                ensure!(
                    self.audio
                        .iter()
                        .any(|a| a.index == i && container.audio_copy(&a.codec)),
                    "Аудиодорожка несовместима с контейнером"
                );
            }
            if let Sub::Embedded(i) = r.sub {
                ensure!(
                    self.subs
                        .iter()
                        .any(|a| a.index == i && container.sub_copy(&a.codec)),
                    "Субтитры несовместимы с контейнером"
                );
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
        p.set_audio(
            audio
                .iter()
                .position(|a| Some(a.index) == info.audio_index)
                .map_or(0, |i| i as i32 + 1),
        );
        p.set_sub(
            subs.iter()
                .position(|a| Some(a.index) == info.sub_index)
                .map_or(0, |i| i as i32 + 1),
        );
        p.set_burn(false);
        p.set_chapters(false);
        p.set_container(0);
        p.set_advanced(false);
        p.set_manual(false);
        p.set_speed(1);
        p.set_preset(1);
        p.set_kbps("4000".into());
        p.set_audio_kbps("128".into());
        p.set_audio_delay("0".into());
        p.set_sub_delay("0".into());
        p.set_width_px(Default::default());
        p.set_height_px(Default::default());
        p.set_audio_file(Default::default());
        p.set_sub_file(Default::default());
        p.set_quality(Default::default());
        let d = Draft {
            session: s.serial.clone(),
            source,
            info,
            duration,
            audio,
            subs,
            external_audio: None,
            external_sub: None,
            container: None,
            encoders: Vec::new(),
            destination,
            destination_explicit: false,
        };
        d.set_range(&p, self)?;
        self.draft.replace(Some(d));
        Ok(())
    }
    fn refresh(&self, ui: &MainWindow) -> Result<Request> {
        let p = ui.global::<ExportPanel>();
        p.set_can_start(false);
        p.set_method_label(Default::default());
        let caps = self.caps.borrow();
        let caps = caps
            .as_ref()
            .context("Закройте панель и повторите проверку FFmpeg")?;
        let mut draft = self.draft.borrow_mut();
        let d = draft.as_mut().context("Откройте панель заново")?;
        d.set_range(&p, self)?;
        let req = if p.get_manual() {
            d.request(ui, self, caps)?
        } else {
            d.auto_request(ui, self, caps)?
        };
        let method = if req.encoding.is_none() {
            "Копирование без перекодирования"
        } else {
            "Точная обрезка с перекодированием"
        };
        p.set_method_label(
            format!(
                "{method} · {} · {}",
                if matches!(req.audio, Audio::None) {
                    "без звука"
                } else {
                    "со звуком"
                },
                if matches!(req.sub, Sub::None) {
                    "без субтитров"
                } else {
                    "с субтитрами"
                }
            )
            .into(),
        );
        let mut summary = vec![format!("{} с", seconds(req.output_us()))];
        if let Audio::Embedded(i) = &req.audio
            && let Some(a) = d.audio.iter().find(|a| a.index == *i)
        {
            summary.push(format!("Аудио #{} {}", a.index, a.language));
        }
        if d.audio.len() > 1 || d.subs.len() > 1 {
            summary.push("Дополнительные дорожки не включены.".into());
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
                if pick == 1 {
                    p.set_audio_file(name(&input.path));
                    d.external_audio = Some(input);
                } else {
                    p.set_sub_file(name(&input.path));
                    d.external_sub = Some(input);
                }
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
    fn pick(self: &Rc<Self>, ui: &MainWindow, kind: i32) -> Result<()> {
        let (suggestion, ext) = {
            let draft = self.draft.borrow();
            let d = draft.as_ref().context("Нет видео")?;
            (
                name(&d.destination).to_string(),
                d.container.context("Выберите контейнер")?.extension(),
            )
        };
        self.start(ui, 0, kind, move |_| {
            let path = match kind {
                0 => dialog::save_file("Экспорт видео", &[("Видео", &[ext])], &suggestion),
                1 => dialog::pick_file(
                    "Заменить звук",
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
            && let Err(e) = x.pick(&ui, kind)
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
