//! Color-only presets. Each editor owns its geometry, history and display state.
//! Use its actual parameter limits on both entry and application. The same
//! color values can be out of range in the other editor.
use crate::{
    ColorPresets, MainWindow, dialog,
    files::{FileVersion, StagedFile},
    image_editor::ImageEditor,
    render::{Renderer, image_edit::ColorAdjustment},
    storage::Store,
    video_tools::{self, VideoEditHistory},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs::File,
    io::Read,
    path::Path,
    rc::Rc,
};

const MAX_PRESETS: usize = 96;
const MAX_DOCUMENT: usize = 8192;
const FILTER: &[(&str, &[&str])] = &[("Пресет цвета Koma", &["json"])];

fn video_compatible(color: &ColorAdjustment) -> bool {
    (0..video_tools::COLOR_FIELDS).all(|field| {
        let (lo, hi) = video_tools::color_range(field);
        (lo..=hi).contains(&video_tools::color_field_value(color, field))
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preset {
    name: String,
    color: ColorAdjustment,
}

impl Preset {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.name.trim() == self.name
                && (1..=48).contains(&self.name.chars().count())
                && !self.name.chars().any(char::is_control),
            "Укажите название от 1 до 48 знаков"
        );
        ensure!(
            ImageEditor::accepts_color(self.color) || video_compatible(&self.color),
            "Значения цвета выходят за допустимые пределы"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: u32,
    preset: Preset,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    version: std::num::NonZeroU32,
    next_id: u32,
    entries: Vec<Entry>,
}

impl Default for Book {
    fn default() -> Self {
        Self {
            version: std::num::NonZeroU32::MIN,
            next_id: 1,
            entries: Vec::new(),
        }
    }
}

impl Book {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version.get() == 1 && self.next_id > 0,
            "Неизвестная версия пресетов"
        );
        ensure!(
            self.entries.len() <= MAX_PRESETS,
            "Можно хранить до {MAX_PRESETS} пресетов"
        );
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for entry in &self.entries {
            entry.preset.validate()?;
            ensure!(
                (1..self.next_id).contains(&entry.id) && ids.insert(entry.id),
                "Некорректный номер пресета"
            );
            ensure!(
                names.insert(entry.preset.name.to_lowercase()),
                "Такое название уже есть"
            );
        }
        Ok(())
    }

    fn index(&self, id: u32) -> Result<usize> {
        self.entries
            .iter()
            .position(|row| row.id == id)
            .context("Выберите пресет")
    }

    fn edit(&self, edit: Edit) -> Result<(Self, i32)> {
        let mut next = self.clone();
        let index = match edit {
            Edit::Create(preset) => {
                let id = next.next_id;
                next.next_id = id.checked_add(1).context("Превышен лимит номеров")?;
                next.entries.push(Entry { id, preset });
                self.entries.len()
            }
            Edit::Rename(id, name) => {
                let i = self.index(id)?;
                next.entries[i].preset.name = name;
                i
            }
            Edit::Update(id, color) => {
                let i = self.index(id)?;
                next.entries[i].preset.color = color;
                i
            }
            Edit::Delete(id) => {
                let i = self.index(id)?;
                next.entries.remove(i);
                i.min(next.entries.len().saturating_sub(1))
            }
        };
        next.validate()?;
        let current = if next.entries.is_empty() {
            -1
        } else {
            index as i32
        };
        Ok((next, current))
    }
}

enum Edit {
    Create(Preset),
    Rename(u32, String),
    Update(u32, ColorAdjustment),
    Delete(u32),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    preset: Preset,
}

fn read_doc(path: &Path) -> Result<Preset> {
    let stamp = FileVersion::read(path)?;
    let mut bytes = vec![];
    File::open(path)?
        .take(MAX_DOCUMENT as u64 + 1)
        .read_to_end(&mut bytes)?;
    stamp.verify(path)?;
    ensure!(bytes.len() <= MAX_DOCUMENT, "Файл пресета больше 8 КиБ");
    let doc: Document = serde_json::from_slice(&bytes).context("Некорректный пресет цвета Koma")?;
    ensure!(doc.version == 1, "Неизвестная версия пресета");
    doc.preset.validate()?;
    Ok(doc.preset)
}

fn write_doc(path: &Path, preset: Preset) -> Result<()> {
    ensure!(
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json")),
        "Укажите имя с расширением .json"
    );
    preset.validate()?;
    let bytes = serde_json::to_vec_pretty(&Document { version: 1, preset })?;
    ensure!(bytes.len() <= MAX_DOCUMENT, "Файл пресета больше 8 КиБ");
    StagedFile::bytes(path, &bytes)?
        .publish_new(path)
        .context("Выберите новое имя файла")?;
    Ok(())
}

struct Session {
    store: Store<Book>,
    book: Book,
}

impl Session {
    fn load() -> Result<Self> {
        let (store, book, error) = Store::<Book>::color_presets();
        if let Some(message) = error {
            anyhow::bail!(message);
        }
        book.validate()?;
        Ok(Self { store, book })
    }

    fn selected(&self, index: i32) -> Result<&Entry> {
        self.book
            .entries
            .get(index as usize)
            .context("Выберите пресет")
    }

    fn perform(
        &mut self,
        op: &str,
        index: i32,
        arg: String,
        color: ColorAdjustment,
    ) -> Result<(i32, &'static str)> {
        let edit = match op {
            "new" => Edit::Create(Preset { name: arg, color }),
            "rename" => Edit::Rename(self.selected(index)?.id, arg),
            "update" => Edit::Update(self.selected(index)?.id, color),
            "delete" => Edit::Delete(self.selected(index)?.id),
            "import" => {
                let Some(path) = dialog::pick_file("Импорт пресета", FILTER) else {
                    return Ok((index, ""));
                };
                Edit::Create(read_doc(&path)?)
            }
            "export" => {
                let preset = self.selected(index)?.preset.clone();
                let Some(path) = dialog::save_file("Экспорт пресета", FILTER, "Koma-color.json")
                else {
                    return Ok((index, ""));
                };
                write_doc(&path, preset)?;
                return Ok((index, "Пресет экспортирован"));
            }
            _ => anyhow::bail!("Неизвестная операция"),
        };
        let (book, current) = self.book.edit(edit)?;
        self.store
            .save(&book)
            .context("Не удалось сохранить пресеты. Откройте панель заново")?;
        self.book = book;
        Ok((
            current,
            if op == "delete" {
                "Пресет удалён"
            } else {
                "Пресет сохранён"
            },
        ))
    }
}

fn apply_video(history: &mut VideoEditHistory, color: ColorAdjustment) -> Result<()> {
    ensure!(
        video_compatible(&color),
        "Пресет выходит за диапазон настроек видео"
    );
    let mut edits = history.current().clone();
    edits.color = color;
    history.push_state(edits);
    Ok(())
}

pub(crate) fn install(
    ui: &MainWindow,
    editor: Rc<RefCell<ImageEditor>>,
    renderer: Rc<RefCell<Renderer>>,
    history: Rc<RefCell<VideoEditHistory>>,
) {
    // At most one outstanding operation. File dialogs, reads, validation and
    // transactional writes run here. Applying a preset never waits for I/O.
    let session = Rc::new(RefCell::new(None::<Session>));
    let copied = Cell::new(None::<ColorAdjustment>);
    let (tx, rx) = crossbeam_channel::bounded(1);
    let weak = ui.as_weak();
    let worker = crate::latest::latest_worker(
        "color-presets",
        move |(mut state, op, index, name, color): Job| {
            let result = (|| {
                if op == "open" {
                    state = Some(Session::load()?);
                }
                let data = state.as_mut().context("Откройте панель пресетов заново")?;
                if op == "open" {
                    return Ok((if data.book.entries.is_empty() { -1 } else { 0 }, ""));
                }
                data.perform(&op, index, name, color)
            })();
            if tx.send((state, result)).is_ok() {
                let _ =
                    weak.upgrade_in_event_loop(|ui| ui.global::<ColorPresets>().invoke_completed());
            }
        },
    );
    let weak = ui.as_weak();
    let slot = session.clone();
    ui.global::<ColorPresets>().on_completed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let view = ui.global::<ColorPresets>();
        let Ok((state, result)) = rx.try_recv() else {
            return;
        };
        match result {
            Ok((index, text)) => {
                if let Some(data) = &state {
                    let names: Vec<slint::SharedString> = data
                        .book
                        .entries
                        .iter()
                        .map(|row| row.preset.name.as_str().into())
                        .collect();
                    view.set_names(slint::ModelRc::new(VecModel::from(names)));
                }
                view.set_current(index);
                view.set_status(text.into());
                view.set_form("".into());
            }
            Err(err) => view.set_status(err.to_string().into()),
        }
        *slot.borrow_mut() = state;
        view.set_busy(false);
    });

    let weak = ui.as_weak();
    ui.global::<ColorPresets>().on_action(move |op, arg| {
        let Some(ui) = weak.upgrade() else { return };
        let view = ui.global::<ColorPresets>();
        if view.get_busy() || ui.get_unsaved_open() {
            return;
        }
        let mode = ui.get_media_mode();
        if op == "open" {
            if ui.get_transport_blocked() || !matches!(mode, 1 | 3) {
                return;
            }
            view.set_form("".into());
            view.set_names(Default::default());
            view.set_current(-1);
            view.set_opened(true);
            session.borrow_mut().take();
        } else if !view.get_opened() {
            return;
        }
        let index = view.get_current();
        let result: Result<()> = (|| {
            ensure!(
                !ui.get_video_compare_active() && !ui.get_compare_active(),
                "Завершите сравнение"
            );
            let current = match mode {
                1 => renderer.borrow().image_pass().color(),
                3 => history.borrow().current().color,
                _ => anyhow::bail!("Откройте изображение или видео"),
            };
            let color = match op.as_str() {
                "copy" => {
                    copied.set(Some(current));
                    view.set_has_copy(true);
                    view.set_status("Цвет скопирован в Koma".into());
                    return Ok(());
                }
                "paste" => copied.get().context("Сначала скопируйте цвет")?,
                "reset" => ColorAdjustment::default(),
                "apply" => {
                    session
                        .borrow()
                        .as_ref()
                        .context("Выберите пресет")?
                        .selected(index)?
                        .preset
                        .color
                }
                _ => {
                    view.set_busy(true);
                    view.set_status("".into());
                    worker((
                        session.borrow_mut().take(),
                        op.to_string(),
                        index,
                        arg.trim().to_owned(),
                        current,
                    ));
                    return Ok(());
                }
            };
            if mode == 1 {
                ensure!(
                    ImageEditor::accepts_color(color),
                    "Пресет выходит за диапазон настроек фото"
                );
                ensure!(
                    editor.borrow_mut().apply_named_color(color),
                    "Завершите редактирование изображения"
                );
            } else {
                apply_video(&mut history.borrow_mut(), color)?;
                crate::sync_video_edits(&ui, &renderer, &history);
            }
            view.set_opened(false);
            Ok(())
        })();
        if let Err(err) = result {
            view.set_status(err.to_string().into());
        }
    });
}

type Job = (Option<Session>, String, i32, String, ColorAdjustment);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        files::test_dir,
        video_tools::{CropRect, VideoEdits},
    };
    use std::fs;

    fn warm(name: &str) -> Preset {
        Preset {
            name: name.into(),
            color: ColorAdjustment {
                temperature: 0.32,
                sharpen: 0.84,
                ..Default::default()
            },
        }
    }

    #[test]
    fn named_colors_keep_identity_and_reject_invalid_updates() {
        let (book, _) = Book::default().edit(Edit::Create(warm("Тёплый"))).unwrap();
        let (book, _) = book.edit(Edit::Create(warm("Холодный"))).unwrap();
        assert!(book.edit(Edit::Rename(1, "холодный".into())).is_err());
        assert!(book.edit(Edit::Rename(1, "  ".into())).is_err());
        let bad = ColorAdjustment {
            brightness: f32::NAN,
            ..Default::default()
        };
        assert!(book.edit(Edit::Update(2, bad)).is_err());
        let (book, _) = book.edit(Edit::Delete(1)).unwrap();
        assert!(book.edit(Edit::Delete(1)).is_err());
        let (book, _) = book.edit(Edit::Rename(2, "Вечер".into())).unwrap();
        let (book, _) = book
            .edit(Edit::Update(2, ColorAdjustment::default()))
            .unwrap();
        let (book, _) = book.edit(Edit::Create(warm("Тёплый"))).unwrap();
        assert_eq!(book.entries[0].id, 2);
        assert_eq!(book.entries[0].preset.name, "Вечер");
        assert!(book.entries[0].preset.color.is_neutral());
        assert_eq!(book.entries[1].id, 3);
        let restored: Book = serde_json::from_slice(&serde_json::to_vec(&book).unwrap()).unwrap();
        restored.validate().unwrap();
        assert_eq!(book, restored);
    }

    #[test]
    fn incompatible_ranges_do_not_clip_or_modify_history() {
        let original = VideoEdits {
            quarter_turns: 1,
            flip_h: true,
            crop: Some(CropRect::new(0.1, 0.2, 0.7, 0.9)),
            ..Default::default()
        };
        let mut history = VideoEditHistory::new(original.clone());
        let photo = ColorAdjustment {
            gamma: 0.21,
            ..Default::default()
        };
        assert!(ImageEditor::accepts_color(photo));
        assert!(apply_video(&mut history, photo).is_err());
        assert!(!history.can_undo());
        let video = ColorAdjustment {
            saturation: 2.6,
            ..Default::default()
        };
        assert!(!ImageEditor::accepts_color(video));
        apply_video(&mut history, video).unwrap();
        apply_video(&mut history, video).unwrap();
        assert_eq!(
            history.current(),
            &VideoEdits {
                color: video,
                ..original.clone()
            }
        );
        assert_eq!(history.undo(), Some(&original));
        assert!(!history.can_undo());
        assert_eq!(history.redo().unwrap().color, video);
        apply_video(&mut history, ColorAdjustment::default()).unwrap();
        assert_eq!(history.current(), &original);
    }

    #[test]
    fn interchange_is_bounded_exclusive_and_color_only() {
        let dir = test_dir();
        let path = dir.join("Тест.json");
        let preset = warm("Тёплый");
        write_doc(&path, preset.clone()).unwrap();
        assert!(write_doc(&path, warm("Другой")).is_err());
        assert_eq!(read_doc(&path).unwrap(), preset);
        let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["version"] = 2.into();
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(read_doc(&path).is_err());
        doc["version"] = 1.into();
        doc["preset"]["color"]["crop"] = true.into();
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(read_doc(&path).is_err());
        fs::write(&path, vec![b' '; MAX_DOCUMENT + 1]).unwrap();
        assert!(read_doc(&path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
