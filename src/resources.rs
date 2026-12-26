//! User video resources. Only the event loop publishes new CPU data. The
//! renderer remains the sole owner of parsed hooks and native ICC objects.
use crate::{MainWindow, Options, dialog, preferences::MAX_SHADERS, profile::Profile, settings};
use anyhow::{Result, ensure};
use slint::ComponentHandle;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let meta = path.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= limit,
        "invalid file or size"
    );
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= limit,
        "invalid resource size"
    );
    Ok(bytes)
}

fn warn(ui: &MainWindow, message: &str) {
    ui.global::<Options>().set_notice(message.into());
    ui.set_status_text(message.into());
}

#[derive(Default, Clone, PartialEq)]
struct Paths {
    shaders: Vec<PathBuf>,
    icc: Option<PathBuf>,
}

// Single producer on the UI thread, at most one active reader plus the
// newest request. No worker survives an empty queue.
#[derive(Default)]
struct Pending {
    running: bool,
    generation: u64,
    latest: Option<Paths>,
}

fn drain(queue: Arc<Mutex<Pending>>, weak: slint::Weak<MainWindow>) {
    loop {
        let (paths, ticket) = {
            let mut slot = queue.lock().unwrap_or_else(|e| e.into_inner());
            let Some(paths) = slot.latest.take() else {
                slot.running = false;
                return;
            };
            (paths, slot.generation)
        };
        let mut failed = false;
        let mut load = |path: &Path, limit| {
            read(path, limit)
                .inspect_err(|error| {
                    tracing::warn!(%error, "video resource unavailable");
                    failed = true;
                })
                .ok()
        };
        let mut shaders = Vec::new();
        for path in paths.shaders {
            if queue.lock().unwrap_or_else(|e| e.into_inner()).generation != ticket {
                break;
            }
            let source = load(&path, 1024 * 1024).map(|data| settings::ShaderSource {
                name: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                data,
            });
            shaders.push((path, source));
        }
        if queue.lock().unwrap_or_else(|e| e.into_inner()).generation != ticket {
            continue;
        }
        let icc = paths
            .icc
            .as_deref()
            .and_then(|path| load(path, 16 * 1024 * 1024));
        let queue = queue.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if queue.lock().unwrap_or_else(|e|e.into_inner()).generation != ticket {
                return;
            }
            let runtime = settings::global();
            runtime.clear_shaders();
            for (path, data) in shaders {
                runtime.push_shader(path, data);
            }
            runtime.set_icc(paths.icc, icc);
            if failed {
                warn(&ui, "Проверьте файлы шейдеров (до 1 МиБ) и ICC (до 16 МиБ). Недоступные файлы пропущены.");
            }
            ui.window().request_redraw();
        });
    }
}

pub fn install(ui: &MainWindow, profile: &Rc<Profile>) -> Rc<dyn Fn()> {
    let queue = Arc::new(Mutex::new(Pending::default()));
    let weak = ui.as_weak();
    let prefs = profile.clone();
    // Platform path separator supports drive letters on Windows. The
    // diagnostic list is never copied back into the stored selection.
    let diagnostic = std::env::var_os("KOMA_SHADERS").map(|list| {
        std::env::split_paths(&list)
            .filter(|p| !p.as_os_str().is_empty())
            .take(MAX_SHADERS)
            .collect::<Vec<_>>()
    });
    let reload: Rc<dyn Fn()> = Rc::new(move || {
        let Some(ui) = weak.upgrade() else { return };
        let paths = {
            let p = prefs.read();
            Paths {
                shaders: diagnostic.as_ref().unwrap_or(&p.shaders).clone(),
                icc: p.icc.clone(),
            }
        };
        let runtime = settings::global();
        ui.set_shader_count(paths.shaders.len() as i32);
        ui.set_icc_path(
            paths
                .icc
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
                .into(),
        );
        if runtime.shader_paths() == paths.shaders && runtime.icc_path() == paths.icc {
            return;
        }
        // Publish the requested paths before I/O, so Clear works even
        // while a read is in flight or after a resource has disappeared.
        runtime.clear_shaders();
        for path in &paths.shaders {
            runtime.push_shader(path.clone(), None);
        }
        runtime.set_icc(paths.icc.clone(), None);
        ui.window().request_redraw();
        let mut pending = queue.lock().unwrap_or_else(|e| e.into_inner());
        pending.generation = pending.generation.wrapping_add(1);
        pending.latest = (paths != Paths::default()).then_some(paths);
        if pending.running || pending.latest.is_none() {
            return;
        }
        pending.running = true;
        let queue = queue.clone();
        let weak = weak.clone();
        std::thread::spawn(move || drain(queue, weak));
    });
    for clear in [true, false] {
        let prefs = profile.clone();
        let update = reload.clone();
        let weak = ui.as_weak();
        let shaders = move || {
            let Some(ui) = weak.upgrade() else { return };
            if std::env::var_os("KOMA_SHADERS").is_some() {
                warn(
                    &ui,
                    "Выбор шейдеров задан через KOMA_SHADERS до перезапуска.",
                );
                return;
            }
            if clear {
                prefs.change(|p| p.shaders.clear());
            } else {
                let paths = dialog::pick_files(
                    "Шейдеры libplacebo",
                    &[("Шейдеры", &["glsl", "hook", "ash"])],
                );
                if paths.is_empty() {
                    return;
                }
                if prefs.read().shaders.len() + paths.len() > MAX_SHADERS {
                    warn(&ui, "Можно выбрать до 16 шейдеров.");
                    return;
                }
                prefs.change(|p| {
                    p.shaders.extend(paths);
                    p.validate();
                });
            }
            update();
        };
        let prefs = profile.clone();
        let update = reload.clone();
        let icc = move || {
            let path = if clear {
                None
            } else {
                let Some(path) =
                    dialog::pick_file("ICC-профиль монитора", &[("ICC-профиль", &["icc", "icm"])])
                else {
                    return;
                };
                Some(path)
            };
            prefs.change(|p| {
                p.icc = path;
                p.validate();
            });
            update();
        };
        if clear {
            ui.on_settings_clear_shaders(shaders);
            ui.on_settings_remove_icc(icc);
        } else {
            ui.on_settings_load_shaders(shaders);
            ui.on_settings_load_icc(icc);
        }
    }
    reload
}

#[test]
fn resource_limit_rejects_truncation_and_non_files() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let size = file.metadata().unwrap().len();
    assert!(read(&file, size - 1).is_err());
    assert_eq!(read(&file, size).unwrap().len() as u64, size);
    assert!(read(file.parent().unwrap(), u64::MAX - 1).is_err());
}
