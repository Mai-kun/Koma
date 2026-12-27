//! Native sessions report intent to the existing UI callbacks. They never own playback.
use crate::{CurrentMedia, MainWindow, router::Playlist};
use slint::ComponentHandle;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Session;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::Session;

#[derive(Clone)]
struct Snapshot {
    generation: u64,
    title: String,
    playing: bool,
    position_us: i64,
    duration_us: i64,
    #[cfg(windows)]
    video: bool,
    #[cfg(target_os = "linux")]
    rate: f64,
    #[cfg(target_os = "linux")]
    can_navigate: bool,
}
enum Action {
    Play,
    Pause,
    Next,
    Previous,
    Seek(i64),
    #[cfg(target_os = "linux")]
    Toggle,
}

#[derive(Clone)]
struct Commands {
    tx: std::sync::mpsc::SyncSender<(u64, Action)>,
    ui: slint::Weak<MainWindow>,
}
impl Commands {
    fn try_send(&self, msg: (u64, Action)) -> Result<(), ()> {
        self.tx.try_send(msg).map_err(|_| ())?;
        self.ui
            .upgrade_in_event_loop(|ui| ui.invoke_transport_command())
            .map_err(|_| ())
    }
}

fn accepts(sent: u64, current: u64, mode: i32, blocked: bool) -> bool {
    sent == current && matches!(mode, 2 | 3) && !blocked
}

#[cfg(windows)]
fn handle(ui: &MainWindow) -> isize {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    ui.window()
        .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => 0,
        })
        .unwrap_or(0)
}

pub fn install(
    ui: &MainWindow,
    generation: Arc<AtomicU64>,
    source: CurrentMedia,
    _playlist: Rc<RefCell<Playlist>>,
    busy: Rc<Cell<bool>>,
    mapped: Rc<Cell<bool>>,
) {
    let (tx, rx) = std::sync::mpsc::sync_channel(16);
    let commands = Commands {
        tx,
        ui: ui.as_weak(),
    };
    let epoch = generation.clone();
    let weak = ui.as_weak();
    let media = source.clone();
    ui.on_transport_command(move || {
        let (Some(ui), Ok((sent, action))) = (weak.upgrade(), rx.try_recv()) else {
            return;
        };
        if !accepts(
            sent,
            epoch.load(Ordering::Acquire),
            ui.get_media_mode(),
            busy.get() || media.borrow().is_none() || ui.get_transport_blocked(),
        ) {
            return;
        }
        match action {
            Action::Play if !ui.get_playing() => ui.invoke_toggle_play(),
            Action::Pause if ui.get_playing() => ui.invoke_toggle_play(),
            #[cfg(target_os = "linux")]
            Action::Toggle => ui.invoke_toggle_play(),
            Action::Next => ui.invoke_next_track(),
            Action::Previous => ui.invoke_prev_track(),
            Action::Seek(us) if ui.get_duration_sec() > 0.0 => {
                ui.invoke_seek_to(us.max(0) as f32 / 1e6)
            }
            _ => {}
        }
    });
    let active = RefCell::new(None::<(u64, Option<Session>, Instant)>);
    let weak = ui.as_weak();
    ui.on_transport_refresh(move |force| {
        let Some(ui) = weak.upgrade() else { return };
        // CLI playback may start before winit maps the native window. A
        // missing HWND must never suppress controls for an entire file.
        if !mapped.get() {
            return;
        }
        let mut slot = active.borrow_mut();
        let source = source.borrow();
        let Some((path, _)) = source
            .as_ref()
            .filter(|_| matches!(ui.get_media_mode(), 2 | 3))
        else {
            *slot = None;
            return;
        };
        let id = generation.load(Ordering::Acquire);
        if let Some((prev, _, when)) = slot.as_ref()
            && *prev == id
            && !force
            && when.elapsed() < Duration::from_secs(1)
        {
            return;
        }
        let state = Snapshot {
            generation: id,
            title: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            playing: ui.get_playing(),
            position_us: (ui.invoke_playback_position() * 1e6) as i64,
            duration_us: (ui.get_duration_sec() * 1e6) as i64,
            #[cfg(windows)]
            video: ui.get_media_mode() == 3,
            #[cfg(target_os = "linux")]
            rate: f64::from(if ui.get_media_mode() == 3 {
                ui.get_video_speed()
            } else {
                ui.get_audio_speed()
            }),
            #[cfg(target_os = "linux")]
            can_navigate: _playlist.borrow().len() > 1,
        };
        if let Some((prev, backend, when)) = slot.as_mut()
            && *prev == id
        {
            if let Some(session) = backend {
                session.update(&state);
            }
            *when = Instant::now();
        } else {
            *slot = None;
            #[cfg(windows)]
            let hwnd = {
                let hwnd = handle(&ui);
                if hwnd == 0 {
                    tracing::debug!("transport waiting for native window");
                    return;
                }
                hwnd
            };
            #[cfg(target_os = "linux")]
            let hwnd = 0;
            *slot = Some((
                id,
                Session::new(hwnd, &state, commands.clone()),
                Instant::now(),
            ));
        }
    });
}

#[test]
fn rejects_stale_modal_and_non_playback_requests() {
    assert!(accepts(5, 5, 2, false));
    assert!(accepts(5, 5, 3, false));
    assert!(!accepts(4, 5, 3, false));
    assert!(!accepts(5, 5, 1, false));
    assert!(!accepts(5, 5, 2, true));
}
