//! Windows selection is installation-wide. The helper owns persistence and
//! shell queries. A checkbox is a local draft until Apply succeeds.
use crate::router::{AUDIO_EXTS, IMAGE_EXTS, VIDEO_EXTS, format_family};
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

    fn matches(&self, ext: &str) -> bool {
        let query = self.filter.trim();
        if let Some(suffix) = query.strip_prefix('.') {
            return ext.starts_with(suffix);
        }
        ext.contains(query) || format_family(ext).to_lowercase().contains(query)
    }

    // Bulk selection and group counts always use the same search scope.
    // A partial group toggles to full. A second click clears that group.
    fn select(&mut self, key: &str, checked: Option<bool>) {
        let mut members = vec![];
        for (group, items) in GROUPS {
            for &ext in items {
                if (key.is_empty() || key == group || key == ext || key == format_family(ext))
                    && self.matches(ext)
                {
                    members.push(ext);
                }
            }
        }
        let add = checked.unwrap_or_else(|| members.iter().any(|e| !self.selected.contains(*e)));
        for ext in members {
            if add {
                self.selected.insert(ext.into());
            } else {
                self.selected.remove(ext);
            }
        }
    }

    fn header(&self, key: &str, items: &[&str], depth: i32) -> AssociationRow {
        let count = items.iter().filter(|e| self.selected.contains(**e)).count();
        AssociationRow {
            key: key.into(),
            title: format!("{key}   {count} / {}", items.len()).into(),
            group: true,
            depth,
            expanded: !self.filter.is_empty() || self.expanded.contains(key),
            selected: count == items.len(),
            partial: count > 0 && count < items.len(),
            ..Default::default()
        }
    }

    fn extension_row(&self, ext: &str, depth: i32, ready: bool) -> AssociationRow {
        let row = self.snapshot.get(ext).filter(|_| ready);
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
        AssociationRow {
            key: ext.into(),
            title: format_family(ext).into(),
            depth,
            selected: self.selected.contains(ext),
            current: handler == Some("koma"),
            status: status.into(),
            ..Default::default()
        }
    }

    fn rows(&self, ready: bool) -> Vec<AssociationRow> {
        let mut rows = vec![];
        for (group, items) in GROUPS {
            let matching: Vec<_> = items.iter().copied().filter(|e| self.matches(e)).collect();
            if matching.is_empty() {
                continue;
            }
            let category = self.header(group, &matching, 0);
            let expanded = category.expanded;
            rows.push(category);
            if !expanded {
                continue;
            }
            // Preserve registry order even when aliases are not contiguous.
            let mut shown = BTreeSet::new();
            for &ext in &matching {
                let name = format_family(ext);
                if !shown.insert(name) {
                    continue;
                }
                let aliases: Vec<_> = matching
                    .iter()
                    .copied()
                    .filter(|e| format_family(e) == name)
                    .collect();
                if aliases.len() == 1 {
                    rows.push(self.extension_row(ext, 1, ready));
                } else {
                    let family = self.header(name, &aliases, 1);
                    let expanded = family.expanded;
                    rows.push(family);
                    if expanded {
                        rows.extend(aliases.into_iter().map(|e| self.extension_row(e, 2, ready)));
                    }
                }
            }
        }
        rows
    }

    fn summary(&self, ready: bool) -> String {
        let total = extensions().count();
        if !ready {
            return format!("Всего расширений: {total}");
        }
        let selected = self.selected.len();
        let defaults = self
            .snapshot
            .values()
            .filter(|r| r.handler == "koma")
            .count();
        let unknown = self
            .snapshot
            .values()
            .filter(|r| r.handler == "unknown")
            .count();
        let mut summary = format!("Выбрано {selected} из {total}");
        if unknown != total {
            summary.push_str(&format!("  ·  Koma по умолчанию: {defaults}"));
        }
        if unknown != 0 {
            summary.push_str(&format!("  ·  Нет данных о выборе Windows: {unknown}"));
        }
        summary
    }

    fn project(&self, ui: &MainWindow, model: &VecModel<AssociationRow>) {
        let opt = ui.global::<Options>();
        let ready = opt.get_associations_ready();
        let rows = self.rows(ready);
        // Keep the focused disclosure control alive as its children appear.
        while model.row_count() > rows.len() {
            model.remove(model.row_count() - 1);
        }
        for (index, row) in rows.into_iter().enumerate() {
            if index < model.row_count() {
                model.set_row_data(index, row);
            } else {
                model.push(row);
            }
        }
        opt.set_associations_count(self.summary(ready).into());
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
    let model = std::rc::Rc::new(VecModel::default());
    ui.global::<Options>()
        .set_associations(model.clone().into());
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
            "search" => m.filter = arg.to_lowercase(),
            "expand" => {
                if !m.expanded.remove(arg) {
                    m.expanded.insert(arg.into());
                }
            }
            "all" | "toggle" if o.get_associations_ready() && !o.get_associations_busy() => {
                if op == "toggle" {
                    m.select(arg, None);
                } else {
                    m.select("", Some(arg == "yes"));
                }
                o.set_associations_status("Чтобы сохранить выбор, нажмите «Применить».".into());
            }
            _ => return,
        }
        m.project(&ui, &model);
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
        assert!(extensions().all(|ext| !format_family(ext).is_empty()));
        // Header keys must be distinct from leaves and other categories.
        let mut keys = BTreeMap::new();
        for (group, items) in GROUPS {
            for &ext in items {
                let family = format_family(ext);
                assert!(!extensions().any(|e| e == family || e == group));
                assert!(!GROUPS.iter().any(|(title, _)| *title == family));
                assert_eq!(*keys.entry(family).or_insert(group), group);
            }
        }
        let text = response();
        assert!(parse(&text).is_some());
        assert!(parse(&text.replace("mp4\t", "exe\t")).is_none());
        assert!(parse(&text.replace("mp4\t", "png\t")).is_none());
        assert!(parse(&text.replace("other", "default")).is_none());
        assert!(parse(&text.replace("mp4\t0\t1\tother\r\n", "")).is_none());
    }

    #[test]
    fn family_and_category_have_three_selection_states() {
        let mut manager = Manager::default();
        manager.receive(parse(&response()).unwrap(), false);
        manager.expanded.insert("Изображения".into());
        manager.expanded.insert("JPEG".into());
        let state = |m: &Manager, title: &str| {
            let row = m.rows(true).into_iter().find(|r| r.key == title).unwrap();
            (row.selected, row.partial)
        };
        assert_eq!(state(&manager, "JPEG"), (false, false));
        manager.select("jfif", None);
        assert_eq!(state(&manager, "JPEG"), (false, true));
        assert_eq!(state(&manager, "Изображения"), (false, true));
        manager.select("JPEG", None);
        assert_eq!(state(&manager, "JPEG"), (true, false));
        assert_eq!(
            manager.selected,
            BTreeSet::from(["jpg", "jpeg", "jpe", "jfif"].map(String::from))
        );
        manager.select("Изображения", None);
        assert_eq!(state(&manager, "Изображения"), (true, false));
        manager.select("JPEG", None);
        assert_eq!(state(&manager, "JPEG"), (false, false));
        assert!(manager.selected.contains("jxl"));
    }

    #[test]
    fn search_projects_aliases_and_limits_bulk_selection_to_matches() {
        let mut manager = Manager::default();
        manager.receive(parse(&response()).unwrap(), false);
        manager.select("flac", None);
        manager.filter = "jpeg".into();
        let rows = manager.rows(true);
        assert!(
            rows.iter()
                .any(|r| r.key == "JPEG" && r.group && r.expanded)
        );
        for ext in ["jpg", "jpeg", "jpe", "jfif"] {
            assert!(
                rows.iter()
                    .any(|r| r.key == ext && !r.group && r.depth == 2)
            );
        }
        assert!(
            rows.iter()
                .any(|r| r.key == "jxl" && r.title == "JPEG XL" && r.depth == 1)
        );
        manager.filter = ".jpeg".into();
        manager.select("Изображения", None);
        assert!(manager.selected.contains("jpeg"));
        assert!(!manager.selected.contains("jpg"));
        manager.select("", Some(false));
        assert_eq!(manager.selected.len(), 1);
        assert!(manager.selected.contains("flac"));
        manager.filter = "matroska".into();
        manager.select("", Some(true));
        assert!(manager.selected.contains("mkv"));
        assert!(manager.selected.contains("mka"));
        manager.filter = "no such format".into();
        assert!(manager.rows(true).is_empty());
        manager.select("", Some(false));
        assert_eq!(manager.selected.len(), 3);
    }

    #[test]
    fn count_only_confirmed_defaults_and_hide_stale_status() {
        let mut manager = Manager::default();
        let text = response()
            .replace("mp4\t0\t1\tother", "mp4\t0\t1\tkoma")
            .replace("jpg\t0\t1\tother", "jpg\t0\t1\tunknown");
        manager.receive(parse(&text).unwrap(), false);
        manager.select("Аудио", None);
        manager.filter = "mp4".into();
        assert!(manager.summary(true).contains("Koma по умолчанию: 1 "));
        assert!(manager.summary(true).ends_with("Windows: 1"));
        assert!(!manager.summary(false).contains("Koma"));
        assert!(!manager.rows(false).iter().any(|r| r.current));
    }

    #[test]
    fn refresh_preserves_edits_and_never_treats_registration_as_default() {
        let mut manager = Manager::default();
        manager.receive(parse(&response()).unwrap(), false);
        manager.select("Видео", None);
        assert_eq!(manager.selected.len(), VIDEO_EXTS.len());
        manager.select("mp4", None);
        manager.receive(
            parse(&response().replace("png\t0", "png\t1")).unwrap(),
            false,
        );
        assert!(manager.selected.contains("png"));
        assert!(manager.selected.contains("mkv"));
        assert!(!manager.selected.contains("mp4"));
        manager.filter = "mp4".into();
        let rows = manager.rows(true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].key, "mp4");
        assert!(!rows[1].current);
        manager.receive(parse(&response()).unwrap(), true);
        assert!(manager.selected.is_empty());
    }
}
