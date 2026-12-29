//! Windows selection is installation-wide. The helper owns persistence and
//! shell queries. A checkbox is a local draft until Apply succeeds.
use crate::router::{AUDIO_EXTS, IMAGE_EXTS, VIDEO_EXTS};
use crate::{AssociationRow, MainWindow, Options, paths};
use slint::{ComponentHandle, Model, VecModel};
use std::collections::{BTreeMap, BTreeSet};

const GROUPS: [(&str, &[&str]); 3] = [
    ("Изображения", IMAGE_EXTS),
    ("Аудио", AUDIO_EXTS),
    ("Видео", VIDEO_EXTS),
];

fn extensions() -> impl Iterator<Item = &'static str> {
    GROUPS
        .into_iter()
        .flat_map(|(_, group)| group.iter().copied())
}

// Display names only. Routing and membership come exclusively from router.
fn name(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG",
        "png" => "PNG",
        "bmp" => "Windows Bitmap",
        "webp" => "WebP",
        "qoi" => "Quite OK Image",
        "ppm" => "Portable Pixmap",
        "pgm" => "Portable Graymap",
        "pam" => "Portable Arbitrary Map",
        "pfm" => "Portable Float Map",
        "jxl" => "JPEG XL",
        "hdr" => "Radiance HDR",
        "ff" | "farbfeld" => "Farbfeld",
        "flac" => "FLAC",
        "mp3" => "MPEG Audio Layer III",
        "mp2" => "MPEG Audio Layer II",
        "ac3" => "Dolby Digital",
        "eac3" => "Dolby Digital Plus",
        "wma" => "Windows Media Audio",
        "ogg" | "oga" => "Ogg Audio",
        "opus" => "Ogg Opus",
        "wav" => "Waveform Audio",
        "m4a" => "MPEG-4 Audio",
        "aac" => "AAC · декодер Windows",
        "aif" | "aiff" => "Audio Interchange File Format",
        "alac" => "Apple Lossless",
        "caf" => "Core Audio Format",
        "mp4" | "m4v" => "MPEG-4 Video",
        "mkv" => "Matroska",
        "webm" => "WebM",
        "avi" => "Audio Video Interleave",
        "mov" => "QuickTime",
        "ts" | "m2ts" => "MPEG Transport Stream",
        "flv" => "Flash Video",
        "wmv" => "Windows Media Video",
        "mpg" | "mpeg" => "MPEG Video",
        "ogv" => "Ogg Video",
        "3gp" => "3GPP",
        "vob" => "DVD Video Object",
        _ => "",
    }
}

#[derive(Default)]
struct Status {
    selected: bool,
    registered: bool,
    handler: String,
}

type Snapshot = BTreeMap<String, Status>;

// Reject incomplete, duplicate, or foreign rows. A partial response must
// never turn into a replacement list that deselects missing extensions.
fn parse(text: &str) -> Option<Snapshot> {
    let mut snapshot = Snapshot::new();
    for line in text.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [
            ext,
            selected @ ("0" | "1"),
            registered @ ("0" | "1"),
            handler @ ("unknown" | "koma" | "other"),
        ] = fields.as_slice()
        else {
            return None;
        };
        let state = Status {
            selected: *selected == "1",
            registered: *registered == "1",
            handler: (*handler).into(),
        };
        if snapshot.insert((*ext).into(), state).is_some() {
            return None;
        }
    }
    (snapshot.len() == extensions().count() && extensions().all(|ext| snapshot.contains_key(ext)))
        .then_some(snapshot)
}

fn query(selection: Option<String>) -> anyhow::Result<String> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("No installation"))?;
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(".koma-install.json"))?)?;
    anyhow::ensure!(receipt["owner"] == "org.koma.Koma");
    let mut cmd = paths::background_command(dir.join("Uninstall.exe"));
    cmd.args(["--silent", "--associations"]);
    if let Some(selected) = selection {
        cmd.arg(format!("--apply={selected}"));
    }
    // Both sides must agree on sandbox mode. Setup verifies its own image,
    // fixed location, receipt and installation before any registry operation.
    match receipt["sandbox"].as_bool() {
        Some(true) => {
            cmd.arg("--test-root").arg(
                dir.parent()
                    .ok_or_else(|| anyhow::anyhow!("No test root"))?,
            );
        }
        Some(false) => {}
        None => anyhow::bail!("Invalid installation receipt"),
    }
    let output = cmd.output()?;
    anyhow::ensure!(output.status.success());
    Ok(String::from_utf8(output.stdout)?)
}

#[derive(Default)]
struct Manager {
    snapshot: Snapshot,
    selected: BTreeSet<String>,
    expanded: BTreeSet<String>,
    filter: String,
}

impl Manager {
    fn receive(&mut self, snapshot: Snapshot, applied: bool) {
        for (ext, row) in &snapshot {
            // On focus regain keep only local edits, picking up choices made
            // from another instance for untouched rows.
            if !applied
                && self
                    .snapshot
                    .get(ext)
                    .is_some_and(|old| old.selected != self.selected.contains(ext))
            {
                continue;
            }
            if row.selected {
                self.selected.insert(ext.clone());
            } else {
                self.selected.remove(ext);
            }
        }
        self.snapshot = snapshot;
    }

    fn toggle(&mut self, key: &str) {
        if let Some((_, group)) = GROUPS.into_iter().find(|(title, _)| *title == key) {
            if group.iter().all(|ext| self.selected.contains(*ext)) {
                self.selected.retain(|ext| !group.contains(&ext.as_str()));
            } else {
                self.selected
                    .extend(group.iter().map(|ext| (*ext).to_owned()));
            }
        } else if self.snapshot.contains_key(key) && !self.selected.remove(key) {
            self.selected.insert(key.into());
        }
    }

    fn rows(&self) -> Vec<AssociationRow> {
        let mut rows = vec![];
        for (group, items) in GROUPS {
            if self.filter.is_empty() {
                let count = items
                    .iter()
                    .filter(|ext| self.selected.contains(**ext))
                    .count();
                let expanded = self.expanded.contains(group);
                rows.push(AssociationRow {
                    key: group.into(),
                    title: format!("{group}   {count} / {}", items.len()).into(),
                    group: true,
                    expanded,
                    selected: count == items.len(),
                    ..Default::default()
                });
                if !expanded {
                    continue;
                }
            }
            for &ext in items {
                if !ext.contains(&self.filter) {
                    continue;
                }
                let row = self.snapshot.get(ext);
                let handler = row.map(|r| r.handler.as_str());
                let who = match handler {
                    Some("koma") => "Koma по умолчанию",
                    Some("other") => "По умолчанию другое приложение",
                    _ => "Приложение неизвестно",
                };
                let status = match row {
                    Some(r) if r.registered => format!("{who} · Koma в списке"),
                    Some(_) => format!("{who} · Регистрация не подтверждена"),
                    None => "Нет данных Windows".into(),
                };
                rows.push(AssociationRow {
                    key: ext.into(),
                    title: name(ext).into(),
                    selected: self.selected.contains(ext),
                    current: handler == Some("koma"),
                    status: status.into(),
                    ..Default::default()
                });
            }
        }
        rows
    }

    fn project(&self, ui: &MainWindow) {
        let opt = ui.global::<Options>();
        let rows = self.rows();
        let model = opt.get_associations();
        if model.row_count() == rows.len() {
            for (index, row) in rows.into_iter().enumerate() {
                model.set_row_data(index, row);
            }
        } else {
            opt.set_associations(slint::ModelRc::new(VecModel::from(rows)));
        }
        opt.set_associations_count(
            format!(
                "Выбрано {} из {}",
                self.selected.len(),
                extensions().count()
            )
            .into(),
        );
    }
}

pub fn refresh(ui: &MainWindow) {
    let opt = ui.global::<Options>();
    if ui.get_settings_open() && opt.get_associations_open() && !opt.get_associations_busy() {
        opt.invoke_association_action("refresh".into(), "".into());
    }
}

pub fn install(ui: &MainWindow) {
    let weak = ui.as_weak();
    let manager = std::cell::RefCell::new(Manager::default());
    ui.global::<Options>().on_association_action(move |op, arg| {
        let Some(ui) = weak.upgrade() else { return };
        let o = ui.global::<Options>();
        let mut m = manager.borrow_mut();
        let op = op.as_str();
        let arg = arg.as_str();
        match op {
            "open" | "refresh" | "apply" if !o.get_associations_busy() => {
                if op == "open" {
                    *m = Manager::default();
                    o.set_associations_ready(false);
                }
                let apply = op == "apply";
                if apply && !o.get_associations_ready() {
                    return;
                }
                let selected = apply.then(|| m.selected.iter().cloned().collect::<Vec<_>>().join(","));
                o.set_associations_busy(true);
                o.set_associations_status(if apply { "Применяем выбор…" } else { "Проверяем данные Windows…" }.into());
                let window = ui.as_weak();
                std::thread::spawn(move || {
                    let result = query(selected).unwrap_or_default();
                    let _ = window.upgrade_in_event_loop(move |ui| {
                        let event = if apply { "applied" } else { "loaded" };
                        ui.global::<Options>().invoke_association_action(event.into(), result.into());
                    });
                });
            }
            "loaded" | "applied" => {
                o.set_associations_busy(false);
                if let Some(snapshot) = parse(arg) {
                    m.receive(snapshot, op == "applied");
                    o.set_associations_ready(true);
                    let retained = m.snapshot.values().any(|r| !r.selected && r.registered);
                    let msg = if retained {
                        "Для снятых форматов выберите другое приложение в Windows и снова примените выбор."
                    } else if op == "applied" {
                        "Выбор сохранён. Приложение по умолчанию выбирает пользователь в Windows."
                    } else {
                        ""
                    };
                    o.set_associations_status(msg.into());
                } else {
                    o.set_associations_ready(false);
                    o.set_associations_status("Проверьте установку Koma и обновите сведения. Состояние регистрации не подтверждено.".into());
                }
            }
            "search" => m.filter = arg.trim().trim_start_matches('.').to_ascii_lowercase(),
            "expand" => {
                if !m.expanded.remove(arg) {
                    m.expanded.insert(arg.into());
                }
            }
            "all" | "toggle" if o.get_associations_ready() && !o.get_associations_busy() => {
                if op == "toggle" {
                    m.toggle(arg);
                } else if arg == "yes" {
                    m.selected = extensions().map(str::to_owned).collect();
                } else {
                    m.selected.clear();
                }
                o.set_associations_status("Чтобы сохранить выбор, нажмите «Применить».".into());
            }
            _ => return,
        }
        m.project(&ui);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> String {
        extensions()
            .map(|ext| format!("{ext}\t0\t1\tother\r\n"))
            .collect()
    }

    #[test]
    fn every_routed_extension_has_a_unique_row_and_name() {
        assert!(extensions().all(|ext| !name(ext).is_empty()));
        let text = response();
        assert!(parse(&text).is_some());
        assert!(parse(&text.replace("mp4\t", "exe\t")).is_none());
        assert!(parse(&text.replace("mp4\t", "png\t")).is_none());
        assert!(parse(&text.replace("other", "default")).is_none());
        assert!(parse(&text.replace("mp4\t0\t1\tother\r\n", "")).is_none());
    }

    #[test]
    fn refresh_preserves_edits_and_never_treats_registration_as_default() {
        let mut manager = Manager::default();
        manager.receive(parse(&response()).unwrap(), false);
        manager.toggle("Видео");
        assert_eq!(manager.selected.len(), VIDEO_EXTS.len());
        manager.toggle("mp4");
        manager.receive(
            parse(&response().replace("png\t0", "png\t1")).unwrap(),
            false,
        );
        assert!(manager.selected.contains("png"));
        assert!(manager.selected.contains("mkv"));
        assert!(!manager.selected.contains("mp4"));
        manager.filter = "mp4".into();
        let rows = manager.rows();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].current);
        manager.receive(parse(&response()).unwrap(), true);
        assert!(manager.selected.is_empty());
    }
}
