//! Window-owned preferences. Only a settled snapshot crosses the thread boundary.
use super::{MainWindow, Options, preferences::Preferences, storage::Store};
use slint::ComponentHandle;
use std::cell::{Ref, RefCell};
use std::rc::Rc;
use std::time::Duration;

pub struct Profile {
    prefs: RefCell<Preferences>,
    timer: slint::Timer,
    writer: RefCell<Option<std::thread::JoinHandle<()>>>,
    store: std::sync::Arc<std::sync::Mutex<Store<Preferences>>>,
    ui: slint::Weak<MainWindow>,
}

impl Profile {
    pub fn new(ui: &MainWindow, prefs: Preferences, store: Store<Preferences>) -> Rc<Self> {
        Rc::new(Self {
            prefs: RefCell::new(prefs),
            timer: Default::default(),
            store: std::sync::Arc::new(std::sync::Mutex::new(store)),
            writer: Default::default(),
            ui: ui.as_weak(),
        })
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
        let weak = self.ui.clone();
        self.writer.replace(Some(std::thread::spawn(move || {
            let result = store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .save(&snapshot);
            if let Err(error) = &result {
                tracing::warn!(%error, "saving preferences");
            }
            if !explicit && result.is_ok() {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let message = if result.is_ok() {
                        "Настройки сохранены"
                    } else {
                        "Не удалось записать preferences.json. Проверьте права и другие окна Koma."
                    };
                    ui.global::<Options>().set_notice(message.into());
                    if result.is_err() {
                        ui.set_status_text(message.into());
                    }
                }
            });
        })));
    }

    // Only after the event loop returns. Never wait for the filesystem on an input path.
    pub fn finish(&self) {
        self.timer.stop();
        if let Some(job) = self.writer.take() {
            let _ = job.join();
        }
        let snapshot = self.read().clone();
        if let Err(error) = self
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .save(&snapshot)
        {
            tracing::warn!(%error, "saving preferences at shutdown");
        }
    }
}
