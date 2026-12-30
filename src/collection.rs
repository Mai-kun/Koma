//! The current mixed queue is separate from both the automatic folder scan
//! and named playlists. Search projects it without changing playback order.
use crate::router::{self, MediaFile, MediaKind, Playlist};
use crate::{Collection, CollectionRow, MainWindow};
use slint::{ComponentHandle, Model, ModelRc, ModelTracker};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_SELECTION: usize = 20_000;
pub type Play = Rc<dyn Fn(Vec<PathBuf>, usize)>;

/// Keep order and exact occurrences, even across directories. Never probe
/// every file from the event loop. The early CLI opener knows the first kind.
pub fn selection(paths: Vec<PathBuf>, start: usize, first: Option<MediaKind>) -> Option<Playlist> {
    if paths.len() > MAX_SELECTION || start >= paths.len() {
        return None;
    }
    let mut items = Vec::with_capacity(paths.len());
    let mut index = None;
    for (i, path) in paths.into_iter().enumerate() {
        let kind = if i == 0 { first } else { None }.or_else(|| router::classify_extension(&path));
        if let Some(kind) = kind
            && path.to_str().is_some()
            && !router::is_playlist(&path)
        {
            if i == start {
                index = Some(items.len());
            }
            items.push(MediaFile { path, kind });
        }
    }
    Some(Playlist::selected(items, index?))
}

/// Winit delivers one event per path in a drop. Collect the burst, with a
/// hard cap and one single-shot timer. Never drop edits by opening each item.
pub fn drop_handler(open: Rc<dyn Fn(Vec<PathBuf>)>) -> impl Fn(PathBuf) {
    let timer = slint::Timer::default();
    let pending = Rc::new(RefCell::new(Vec::new()));
    move |path| {
        if pending.borrow().len() <= MAX_SELECTION {
            pending.borrow_mut().push(path);
        }
        let pending = pending.clone();
        let open = open.clone();
        timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(45),
            move || {
                let paths = pending.take();
                open(paths);
            },
        );
    }
}

struct Projection {
    original: Vec<MediaFile>,
    order: Vec<usize>,
    visible: Vec<usize>,
}

impl Model for Projection {
    type Data = CollectionRow;

    fn row_count(&self) -> usize {
        self.visible.len()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        let &index = self.visible.get(row)?;
        let item = &self.original[self.order[index]];
        let path = &item.path;
        Some(CollectionRow {
            index: index as i32,
            name: path.file_name()?.to_str()?.into(),
            folder: path.parent()?.to_str()?.into(),
            path: path.to_str()?.into(),
            kind: match item.kind {
                MediaKind::Image => 0,
                MediaKind::Audio => 1,
                MediaKind::Video => 2,
            },
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &()
    }
}

struct Request {
    id: u64,
    files: Vec<MediaFile>,
    query: String,
    sort: i32,
    descending: bool,
}

impl Request {
    fn project(self, current: &AtomicU64) -> Option<Projection> {
        let cancelled = || current.load(Ordering::Acquire) != self.id;
        let mut order: Vec<_> = (0..self.files.len()).collect();
        if self.sort != 0 {
            let mut keys = Vec::with_capacity(order.len());
            for item in &self.files {
                if cancelled() {
                    return None;
                }
                let name = item.path.file_name()?.to_str()?.to_lowercase();
                let modified = if self.sort == 2 {
                    item.path.metadata().and_then(|m| m.modified()).ok()
                } else {
                    None
                };
                let bytes = if self.sort == 3 {
                    item.path.metadata().map(|m| m.len()).ok()
                } else {
                    None
                };
                let kind = (self.sort == 4).then_some(match item.kind {
                    MediaKind::Image => 0,
                    MediaKind::Audio => 1,
                    MediaKind::Video => 2,
                });
                keys.push(((modified, bytes, kind), name));
            }
            order.sort_by(|&a, &b| {
                let cmp = keys[a]
                    .0
                    .cmp(&keys[b].0)
                    .then_with(|| router::natural_cmp(&keys[a].1, &keys[b].1))
                    .then_with(|| self.files[a].path.cmp(&self.files[b].path));
                if self.descending { cmp.reverse() } else { cmp }
            });
        }
        let mut visible = Vec::new();
        for (i, &source) in order.iter().enumerate() {
            if cancelled() {
                return None;
            }
            if self.query.is_empty()
                || self.files[source]
                    .path
                    .to_str()?
                    .to_lowercase()
                    .contains(&self.query)
            {
                visible.push(i);
            }
        }
        Some(Projection {
            original: self.files,
            order,
            visible,
        })
    }
}

/// A single lazy worker owns metadata reads. Stale results never replace a
/// changed queue, and closing the panel cancels further metadata lookups.
pub fn install(
    ui: &MainWindow,
    queue: Rc<RefCell<Playlist>>,
    pending: Rc<Cell<bool>>,
    refresh: Rc<dyn Fn()>,
    before_mutation: Rc<dyn Fn()>,
) {
    let panel = ui.global::<Collection>();
    let revision = Arc::new(AtomicU64::new(0));
    let (tx, rx) = crossbeam_channel::bounded(1);
    let submit = {
        let weak = ui.as_weak();
        let revision = revision.clone();
        crate::latest::latest_worker("queue-order", move |request: Request| {
            let id = request.id;
            let sorting = request.sort != 0;
            if let Some(projection) = request.project(&revision)
                && tx.send((id, sorting, projection)).is_ok()
            {
                let _ = weak.upgrade_in_event_loop(|ui| ui.global::<Collection>().invoke_ready());
            }
        })
    };
    {
        let queue = queue.clone();
        let weak = ui.as_weak();
        let revision = revision.clone();
        let pending = pending.clone();
        let before_mutation = before_mutation.clone();
        panel.on_project(move |sort, descending| {
            let Some(ui) = weak.upgrade() else { return };
            let panel = ui.global::<Collection>();
            if !panel.get_opened() {
                return;
            }
            before_mutation();
            let id = revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            panel.set_busy(true);
            if pending.get() {
                panel.set_status("Чтение папки…".into());
                return;
            }
            panel.set_status("Подготовка списка…".into());
            submit(Request {
                id,
                files: queue.borrow().items().to_vec(),
                query: panel.get_query().trim().to_lowercase(),
                sort,
                descending,
            });
        });
    }
    {
        let weak = ui.as_weak();
        let queue = queue.clone();
        let revision = revision.clone();
        let refresh = refresh.clone();
        let before_mutation = before_mutation.clone();
        panel.on_ready(move || {
            let Ok((id, sorting, projection)) = rx.try_recv() else {
                return;
            };
            if id != revision.load(Ordering::Acquire) {
                return;
            }
            let Some(ui) = weak.upgrade() else { return };
            let panel = ui.global::<Collection>();
            if projection.original != queue.borrow().items() || pending.get() {
                panel.invoke_project(0, false);
                return;
            }
            if sorting {
                before_mutation();
                if id != revision.load(Ordering::Acquire) {
                    return;
                }
                if projection.original != queue.borrow().items() || pending.get() {
                    panel.invoke_project(0, false);
                    return;
                }
                queue.borrow_mut().reorder(&projection.order);
                refresh();
            }
            panel.set_current(queue.borrow().position() as i32);
            panel.set_status(
                format!(
                    "{} из {}",
                    projection.visible.len(),
                    projection.original.len()
                )
                .into(),
            );
            panel.set_rows(ModelRc::new(projection));
            panel.set_busy(false);
        });
    }
    {
        let weak = ui.as_weak();
        panel.on_dismiss(move || {
            revision.fetch_add(1, Ordering::AcqRel);
            if let Some(ui) = weak.upgrade() {
                let panel = ui.global::<Collection>();
                panel.set_opened(false);
                panel.set_rows(ModelRc::default());
                panel.set_query(Default::default());
            }
        });
    }
    {
        let weak = ui.as_weak();
        panel.on_append(move || {
            let Some(ui) = weak.upgrade() else { return };
            let panel = ui.global::<Collection>();
            if panel.get_busy() {
                return;
            }
            before_mutation();
            let paths = crate::pick_files();
            if paths.is_empty() {
                return;
            }
            let items = paths
                .into_iter()
                .filter_map(|path| {
                    let kind = router::classify_extension(&path)?;
                    path.to_str()?;
                    Some(MediaFile { path, kind })
                })
                .collect::<Vec<_>>();
            if items.is_empty() || queue.borrow().len() + items.len() > MAX_SELECTION {
                panel.set_status("Выберите медиафайлы. Максимум 20 000 в очереди.".into());
                return;
            }
            before_mutation();
            queue.borrow_mut().append(items);
            refresh();
            panel.invoke_project(0, false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn sorted(list: &Playlist, sort: i32, descending: bool, query: &str) -> Projection {
        Request {
            id: 8,
            files: list.items().to_vec(),
            query: query.into(),
            sort,
            descending,
        }
        .project(&AtomicU64::new(8))
        .unwrap()
    }

    #[test]
    fn collection_rows_project_media_kind_without_losing_occurrence() {
        let paths = ["dir/01.png", "dir/02.wav", "dir/03.mp4", "dir/01.png"];
        let list = selection(paths.map(PathBuf::from).to_vec(), 3, None).unwrap();
        let rows = sorted(&list, 0, false, "");
        let kinds: Vec<_> = (0..rows.row_count())
            .map(|index| rows.row_data(index).unwrap().kind)
            .collect();
        assert_eq!(kinds, [0, 1, 2, 0]);
        assert_eq!(rows.row_data(3).unwrap().index, 3);
        assert_eq!(list.position(), 3);
    }

    #[test]
    fn duplicate_occurrences_survive_queue_changes() {
        let paths = ["z/30.wav", "z/2.wav", "z/30.wav", "a/2.wav", "ярко/1.png"];
        let mut list = selection(paths.map(PathBuf::from).to_vec(), 2, None).unwrap();
        assert!(list.curated());
        list.set_shuffle(true);
        list.set_repeat_mode(router::RepeatMode::All);
        let mut shuffled = list.clone();
        let projection = sorted(&list, 1, false, "z/");
        assert_eq!(projection.order, [4, 3, 1, 0, 2]);
        assert_eq!(projection.visible, [2, 3, 4]);
        assert_eq!(projection.row_data(0).unwrap().index, 2);
        list.reorder(&projection.order);
        assert_eq!(list.position(), 4);
        for _ in 0..list.len() {
            assert_eq!(list.on_track_ended(), shuffled.on_track_ended());
        }
        assert!(list.jump_index(4));
        list.remove_at(3);
        assert_eq!(list.position(), 3);
        list.append(vec![MediaFile {
            path: "z/30.wav".into(),
            kind: MediaKind::Audio,
        }]);
        assert_eq!(list.position(), 3);
        assert!(list.replace_path(Path::new("z/30.wav"), "b.wav".into()));
        assert_eq!(list.items()[4].path, Path::new("b.wav"));
        let _ = list.remove(Path::new("b.wav"));
        assert_eq!(list.len(), 3);
        assert!(list.index_of(Path::new("b.wav")).is_none());
        for _ in 0..list.len() {
            assert!(list.next().is_some());
        }
    }

    #[test]
    fn large_queue_search_never_opens_unselected_files() {
        let paths = (0..MAX_SELECTION)
            .map(|i| PathBuf::from(format!("Папка/Файл{i}.jpg")))
            .collect();
        let list = selection(paths, 100, None).unwrap();
        let rows = sorted(&list, 1, true, "файл104.");
        assert_eq!(rows.visible.len(), 1);
        assert_eq!(rows.row_data(0).unwrap().name.as_str(), "Файл104.jpg");
        assert_eq!(list.position(), 100);
        assert!(
            Request {
                id: 7,
                files: list.items().to_vec(),
                sort: 2,
                descending: false,
                query: String::new()
            }
            .project(&AtomicU64::new(8))
            .is_none()
        );
        assert!(selection(vec![PathBuf::from("a.wav"); MAX_SELECTION + 1], 0, None).is_none());
    }

    #[test]
    fn metadata_and_type_order_have_distinct_keys() {
        use std::{
            fs,
            time::{Duration, SystemTime},
        };
        let base = std::env::temp_dir().join(format!(
            "koma-queue-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&base).unwrap();
        let paths = ["a.mp4", "c.jpg", "b.mp3"].map(|file| base.join(file));
        for (i, p) in paths.iter().enumerate() {
            let f = fs::File::create_new(p).unwrap();
            f.set_len([44, 6, 104][i]).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs([260, 170, 60][i]))
                .unwrap();
        }
        let list = selection(paths.to_vec(), 0, None).unwrap();
        assert_eq!(sorted(&list, 2, false, "").order, [2, 1, 0]);
        assert_eq!(sorted(&list, 3, false, "").order, [1, 0, 2]);
        assert_eq!(sorted(&list, 4, false, "").order, [1, 2, 0]);
        for path in paths {
            fs::remove_file(path).unwrap();
        }
        fs::remove_dir(base).unwrap();
    }

    #[test]
    fn multi_selection_does_not_expand_playlist_references() {
        let paths = ["a.m3u", "a.wav", "a.m3u8", "a.mp3"].map(PathBuf::from);
        assert!(selection(paths.to_vec(), 0, None).is_none());
        let list = selection(paths.to_vec(), 3, None).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list.position(), 1);
    }
}
