//! Window-owned preferences. Only a settled snapshot crosses the thread boundary.
use super::{MainWindow, Options, preferences::Preferences, storage::Store};
use crate::{files::FileVersion, history::State, window_state};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};

struct Documents {
    preferences: Store<Preferences>,
    state: Store<State>,
}

impl Documents {
    fn save(&mut self, prefs: &Preferences, state: &State) -> anyhow::Result<()> {
        let config = self.preferences.save(prefs);
        // An unreadable preferences file must never trigger deletion of history.
        let session = self.state.save(state);
        config.and(session)
    }
}
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub struct Profile {
    prefs: RefCell<Preferences>,
    state: RefCell<State>,
    active: RefCell<Option<PathBuf>>,
    held_position: Cell<Option<u64>>,
    sampled: Cell<Option<Instant>>,
    timer: slint::Timer,
    writer: RefCell<Option<std::thread::JoinHandle<()>>>,
    store: std::sync::Arc<std::sync::Mutex<Documents>>,
    ui: slint::Weak<MainWindow>,
}

impl Profile {
    pub fn new(ui: &MainWindow, prefs: Preferences, store: Store<Preferences>) -> Rc<Self> {
        let start = std::time::Instant::now();
        let (file, mut state, warning) = Store::<State>::load(true);
        state.validate();
        if let Some(message) = warning {
            ui.global::<Options>().set_notice(message.into());
        }
        tracing::info!(target:"app", load_us=start.elapsed().as_micros() as u64,"state loaded");
        let profile = Rc::new(Self {
            state: RefCell::new(state),
            active: Default::default(),
            held_position: Cell::new(None),
            sampled: Cell::new(None),
            prefs: RefCell::new(prefs),
            timer: Default::default(),
            store: std::sync::Arc::new(std::sync::Mutex::new(Documents {
                preferences: store,
                state: file,
            })),
            writer: Default::default(),
            ui: ui.as_weak(),
        });
        let weak = Rc::downgrade(&profile);
        ui.global::<Options>().on_resume_choice(move |choice| {
            if let Some(profile) = weak.upgrade() {
                profile.choose_position(choice);
            }
        });
        let weak = Rc::downgrade(&profile);
        ui.global::<Options>()
            .on_toolbar_group(move |group, visible| {
                if let Some(profile) = weak.upgrade() {
                    profile.change(|p| {
                        p.toolbar.set_group(group.as_str(), visible);
                    });
                    if let Some(ui) = profile.ui.upgrade() {
                        profile.project_toolbar(&ui);
                    }
                }
            });
        let weak = Rc::downgrade(&profile);
        ui.global::<Options>().on_toolbar_reset(move |mode| {
            if let Some(profile) = weak.upgrade() {
                profile.change(|p| {
                    p.toolbar.reset_mode(mode.as_str());
                });
                if let Some(ui) = profile.ui.upgrade() {
                    profile.project_toolbar(&ui);
                }
            }
        });
        profile.project_toolbar(ui);
        profile
    }

    fn project_toolbar(&self, ui: &MainWindow) {
        let p = self.read();
        let options = ui.global::<Options>();
        options.set_toolbar_image_edit_tools(p.toolbar.image_edit_tools);
        options.set_toolbar_image_filmstrip(p.toolbar.image_filmstrip);
        options.set_toolbar_video_steps(p.toolbar.video_steps);
        options.set_toolbar_video_picture_tools(p.toolbar.video_picture_tools);
        options.set_toolbar_video_snapshot(p.toolbar.video_snapshot);
        options.set_toolbar_audio_sound_tools(p.toolbar.audio_sound_tools);
        options.set_toolbar_audio_metadata_tools(p.toolbar.audio_metadata_tools);
        options.set_toolbar_audio_list(p.toolbar.audio_list);
    }

    pub fn project(&self, ui: &MainWindow) {
        self.project_toolbar(ui);
        let p = self.read();
        let options = ui.global::<Options>();
        #[cfg(windows)]
        {
            options.set_update_policy(p.update_policy.into());
            options.set_update_interval(i32::from(p.update_weekly));
            options.set_last_check(if p.last_update == 0 {
                Default::default()
            } else {
                let elapsed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
                    .saturating_sub(p.last_update);
                format!("{} мин. назад", elapsed / 60).into()
            });
        }
        ui.global::<super::Design>()
            .set_zoom_index(p.ui_scale.into());
        options.set_remember_window(p.remember_window);
        options.set_fixed_opening_volume(p.fixed_opening_volume);
        options.set_opening_volume((p.opening_volume * 100.0).round() as i32);
        options.set_history(p.history);
        options.set_resume_mode(p.resume_mode());
        let mut rows = Vec::new();
        if p.history {
            for item in &self.state.borrow().recent {
                rows.push(slint::SharedString::from(
                    item.path.to_string_lossy().as_ref(),
                ));
            }
        }
        options.set_recents(Rc::new(slint::VecModel::from(rows)).into());
    }

    pub fn recent(self: &Rc<Self>, index: i32, op: i32) -> Option<PathBuf> {
        let mut state = self.state.borrow_mut();
        let i = index as usize;
        match op {
            0 if self.read().history => return state.recent.get(i).map(|item| item.path.clone()),
            1 if i < state.recent.len() => {
                state.recent.remove(i);
            }
            2 => state.recent.clear(),
            _ => return None,
        }
        self.schedule();
        None
    }

    pub fn privacy(self: &Rc<Self>, ui: &MainWindow, id: &str, value: i32) {
        let enabled = value != 0;
        let mut state = self.state.borrow_mut();
        if id == "remember-window" {
            if !enabled {
                state.window = None;
            }
            self.change(|p| p.remember_window = enabled);
        } else if id == "history" {
            self.change(|p| {
                p.history = enabled;
                if !enabled {
                    state.recent.clear();
                    p.set_resume_mode(0);
                }
            });
        } else if id == "resume" {
            self.change(|p| p.set_resume_mode(value));
            if !self.read().resume {
                state.forget_positions();
            }
        }
        if !self.read().resume {
            self.release_position();
        }
        drop(state);
        self.project(ui);
    }

    pub fn may_resume(&self, path: &Path) -> bool {
        self.read().history
            && self.read().resume
            && std::path::absolute(path).is_ok_and(|path| self.state.borrow().has_bookmark(&path))
    }

    pub fn opened(
        self: &Rc<Self>,
        ui: &MainWindow,
        path: &Path,
        version: Option<FileVersion>,
        duration: u64,
        can_resume: bool,
    ) {
        if !self.read().history {
            return;
        }
        let Ok(path) = std::path::absolute(path) else {
            return;
        };
        let resume = self.read().resume && can_resume;
        let target = self
            .state
            .borrow_mut()
            .opened(&path, version, duration, resume);
        if duration > 0 {
            self.active.replace(Some(path));
            self.sampled.set(None);
        }
        if ui.get_settings_open() {
            self.project(ui);
        }
        if let Some(us) = target {
            if self.read().offer_resume {
                // Music is held by Player::play. A deliberate video pause also
                // survives the render pass releasing its first-frame gate.
                if ui.get_playing() {
                    ui.invoke_toggle_play();
                }
                self.held_position.set(Some(us));
                ui.global::<Options>()
                    .set_resume_position(crate::fmt_time(us).into());
                tracing::info!(target:"app",position_us=us,"offered resume");
            } else {
                Self::request_resume(ui, us);
            }
        }
        self.schedule();
    }

    fn request_resume(ui: &MainWindow, us: u64) {
        ui.invoke_seek_to(us as f32 / 1e6);
        tracing::info!(target:"app",position_us=us,"requested resume");
    }

    fn choose_position(self: &Rc<Self>, choice: i32) {
        let (Some(ui), Some(us)) = (self.ui.upgrade(), self.held_position.get()) else {
            return;
        };
        let options = ui.global::<Options>();
        if options.get_resume_position().is_empty() {
            return;
        }
        options.set_resume_position(Default::default());
        // Cancel leaves the new file paused. Closing or switching while
        // paused must not overwrite the old bookmark with a zero clock.
        if !matches!(choice, 1 | 2) || self.read().resume_mode() != 1 {
            return;
        }
        if choice == 1 {
            Self::request_resume(&ui, us);
            if ui.get_position_sec() == 0.0 {
                return; // seek submission failed, keep the old bookmark
            }
        } else if let Some(path) = self.active.borrow().as_ref() {
            self.state.borrow_mut().checkpoint(path, 0);
            self.schedule();
        }
        self.held_position.set(None);
        if !ui.get_playing() {
            ui.invoke_toggle_play();
        }
    }

    pub fn release_position(&self) {
        if self.held_position.take().is_some()
            && let Some(ui) = self.ui.upgrade()
        {
            ui.global::<Options>()
                .set_resume_position(Default::default());
        }
    }

    // Sample the existing playback tick only for opt-in users. The normal
    // debounced writer persists the last good point even on a long session.
    // No new crash marker, startup file probing or automatic reopening.
    pub fn sample(self: &Rc<Self>, position: impl FnOnce() -> Option<u64>) {
        if self.held_position.get().is_some() || !self.read().resume || !self.read().history {
            return;
        }
        let active = self.active.borrow();
        let Some(path) = active.as_ref() else { return };
        let Some(last) = self.sampled.get() else {
            self.sampled.set(Some(Instant::now()));
            return;
        };
        if last.elapsed() >= Duration::from_secs(30) {
            self.sampled.set(Some(Instant::now()));
            if let Some(us) = position()
                && self.state.borrow_mut().checkpoint(path, us)
            {
                self.schedule();
            }
        }
    }

    pub fn checkpoint(self: &Rc<Self>, position: Option<u64>) {
        let preserve = self.held_position.get().is_some();
        self.release_position();
        if let Some(path) = self.active.take()
            && !preserve
            && self.read().resume
            && self.read().history
        {
            self.state
                .borrow_mut()
                .checkpoint(&path, position.unwrap_or_default());
            self.schedule();
        }
    }

    pub fn capture(&self) {
        if self.read().remember_window
            && std::env::var_os("KOMA_WIN").is_none()
            && let Some(ui) = self.ui.upgrade()
        {
            let mut s = self.state.borrow_mut();
            s.window = window_state::capture(&ui, s.window.take());
        }
    }

    pub fn restore_window(&self, ui: &MainWindow) {
        if self.read().remember_window
            && std::env::var_os("KOMA_WIN").is_none()
            && let Some(g) = self.state.borrow().window.as_ref()
        {
            window_state::restore(ui, g);
        }
    }

    pub fn read(&self) -> Ref<'_, Preferences> {
        self.prefs.borrow()
    }

    pub fn change(self: &Rc<Self>, edit: impl FnOnce(&mut Preferences)) {
        edit(&mut self.prefs.borrow_mut());
        self.schedule();
    }

    fn schedule(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(750),
            move || {
                if let Some(this) = weak.upgrade() {
                    this.flush(false);
                }
            },
        );
    }

    pub fn save(self: &Rc<Self>) {
        self.flush(true);
    }

    fn flush(self: &Rc<Self>, explicit: bool) {
        self.timer.stop();
        if self
            .writer
            .borrow()
            .as_ref()
            .is_some_and(|job| !job.is_finished())
        {
            self.schedule();
            return;
        }
        let store = self.store.clone();
        let snapshot = self.read().clone();
        let state = self.state.borrow().clone();
        let weak = self.ui.clone();
        self.writer.replace(Some(std::thread::spawn(move || {
            let result = store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .save(&snapshot,&state);
            if let Err(error) = &result {
                tracing::warn!(%error, "saving preferences");
            }
            if !explicit && result.is_ok() {return}
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let message = if result.is_ok() {
                        "Настройки сохранены"
                    } else {
                        "Не удалось сохранить настройки или историю. Проверьте права и другие окна Koma."
                    };
                    ui.global::<Options>().set_notice(message.into());
                    if result.is_err() {
                        ui.set_status_text(message.into());
                    }
                }
            });
        })));
    }

    pub fn reset(self: &Rc<Self>, ui: &MainWindow) {
        #[cfg(windows)]
        ui.global::<Options>()
            .invoke_update_action("reset".into(), 0);
        self.change(|p| *p = Preferences::default());
        *self.state.borrow_mut() = State::default();
        self.active.take();
        self.release_position();
        self.project(ui);
    }

    // Only after the event loop returns. Never wait for the filesystem on an input path.
    pub fn finish(&self) -> bool {
        self.timer.stop();
        let joined = self.writer.take().is_none_or(|job| job.join().is_ok());
        let snapshot = self.read().clone();
        let state = self.state.borrow().clone();
        if let Err(error) = self
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .save(&snapshot, &state)
        {
            tracing::warn!(%error, "saving preferences at shutdown");
            return false;
        }
        #[cfg(windows)]
        let joined = joined
            && self
                .store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .preferences
                .current_for_install();
        joined
    }
}
