//! Hover never borrows a playback frame or changes a seek serial. A single
//! independent child can be decoding, with at most one newer request pending.
use crate::video_export::{Control, Input, thumbnail::Frame};
use crate::video_tools::{AspectMode, dest_rect_edits, meta_quarters};
use crate::{CurrentMedia, MainWindow, player::Player, router::MediaKind};
use crossbeam_channel::{Receiver, Sender, bounded};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, atomic::AtomicU64};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const CACHE: usize = 12;

struct Job {
    frame: Frame,
    session: Arc<AtomicU64>,
    control: Arc<Control>,
}

// Move decoded pixels into shared ownership once, so cache hits and queued UI
// completions do not allocate another pixel Vec. The UI still copies to Slint.
fn cached_frame(
    frames: &mut VecDeque<(u64, Arc<Vec<u8>>)>,
    time_us: u64,
    load: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<Arc<Vec<u8>>> {
    if let Some((_, bytes)) = frames.iter().find(|f| f.0 == time_us) {
        return Some(Arc::clone(bytes));
    }
    let bytes = Arc::new(load()?);
    if frames.len() == CACHE {
        frames.pop_front();
    }
    frames.push_back((time_us, Arc::clone(&bytes)));
    Some(bytes)
}

fn decode(rx: Receiver<Job>, window: slint::Weak<MainWindow>) {
    // At most 12 x 256 x 144 RGBA8 pixels, discarded on a session change.
    let mut frames = VecDeque::new();
    let mut source = None;
    for Job {
        frame,
        session,
        control,
    } in rx
    {
        if control.cancelled() {
            continue;
        }
        if !source.as_ref().is_some_and(|id| Arc::ptr_eq(&session, id)) {
            frames.clear();
            source = Some(session);
        }
        let rgba = cached_frame(&mut frames, frame.time_us, || frame.decode(&control).ok());
        let (width, height) = frame.size;
        if control.cancelled() {
            continue;
        }
        let _ = window.upgrade_in_event_loop(move |ui| {
            // The pointer or source can change while this completion waits.
            if !control.cancelled() {
                if let Some(bytes) = rgba {
                    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                        bytes.as_slice(),
                        width,
                        height,
                    );
                    ui.set_preview_image(slint::Image::from_rgba8(buffer));
                }
                ui.set_preview_loading(false);
            }
        });
    }
}

struct Worker {
    tx: Sender<Job>,
    pending: Receiver<Job>,
    thread: JoinHandle<()>,
    active: Option<Arc<Control>>,
}

impl Worker {
    fn new(window: slint::Weak<MainWindow>) -> std::io::Result<Self> {
        let (tx, rx) = bounded(1);
        let pending = rx.clone();
        let thread = thread::Builder::new()
            .name("video-preview".into())
            .spawn(move || decode(rx, window))?;
        Ok(Self {
            tx,
            pending,
            thread,
            active: None,
        })
    }

    fn cancel(&mut self) {
        if let Some(control) = self.active.take() {
            control.cancel();
            self.thread.thread().unpark();
        }
        let _ = self.pending.try_recv();
    }

    fn start(&mut self, frame: Frame, session: Arc<AtomicU64>) -> bool {
        self.cancel();
        let control = Arc::new(Control::default());
        self.active = Some(control.clone());
        self.tx
            .try_send(Job {
                frame,
                session,
                control,
            })
            .is_ok()
    }
}

pub(crate) struct Preview {
    debounce: Rc<Timer>,
    worker: Rc<RefCell<Option<Worker>>>,
}

// Keep the endpoint inside the last quarter-second, even exactly at 100%.
fn sample(bucket: i32, duration: u64) -> Option<u64> {
    let last = duration.checked_sub(1)? / 250_000;
    Some(u64::try_from(bucket).ok()?.min(last) * 250_000)
}

fn request(
    player: &Player,
    current: &CurrentMedia,
    bucket: i32,
) -> Option<(Frame, Arc<AtomicU64>)> {
    let session = player.video_session()?;
    let info = &session.info;
    let (path, MediaKind::Video) = current.borrow().clone()? else {
        return None;
    };
    if !(1..=8192).contains(&info.width)
        || !(1..=8192).contains(&info.height)
        || info.width * info.height > 7680 * 4320
    {
        return None;
    }
    let turns = meta_quarters(info.rotation_deg);
    let (_, _, w, h) = dest_rect_edits(
        info.width as f32,
        info.height as f32,
        info.sar,
        turns,
        AspectMode::Auto,
        256.0,
        144.0,
    );
    let frame = Frame {
        source: Input {
            path,
            version: info.source_version?,
        },
        stream: info.video_index,
        time_us: sample(bucket, info.duration_us?)?,
        origin_us: info.origin_us,
        turns,
        size: (w.round() as u32, h.round() as u32),
    };
    Some((frame, session.serial.clone()))
}

impl Preview {
    pub(crate) fn install(
        ui: &MainWindow,
        player: Rc<RefCell<Player>>,
        current: CurrentMedia,
    ) -> Self {
        let debounce = Rc::new(Timer::default());
        let worker = Rc::new(RefCell::new(None::<Worker>));
        let instance = Self {
            debounce: debounce.clone(),
            worker: worker.clone(),
        };
        let weak = ui.as_weak();
        ui.on_timeline_preview(move |bucket| {
            debounce.stop();
            if let Some(active) = worker.borrow_mut().as_mut() {
                active.cancel();
            }
            let Some(ui) = weak.upgrade() else { return };
            ui.set_preview_image(Default::default());
            ui.set_preview_loading(bucket >= 0);
            if bucket < 0 {
                return;
            }
            let weak = weak.clone();
            let worker = worker.clone();
            let current = current.clone();
            let player = player.clone();
            debounce.start(
                TimerMode::SingleShot,
                Duration::from_millis(120),
                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let mut slot = worker.borrow_mut();
                    if let Some((frame, session)) = request(&player.borrow(), &current, bucket) {
                        if slot.is_none() {
                            *slot = Worker::new(ui.as_weak()).ok();
                        }
                        if slot.as_mut().is_some_and(|w| w.start(frame, session)) {
                            return;
                        }
                    }
                    ui.set_preview_loading(false);
                },
            );
        });
        instance
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.debounce.stop();
        if let Some(mut worker) = self.worker.take() {
            worker.cancel();
            drop(worker.tx);
            let _ = worker.thread.join();
        }
    }
}

#[test]
fn timeline_buckets_are_bounded_by_duration() {
    assert_eq!(sample(-1, 1_000_000), None);
    assert_eq!(sample(0, 0), None);
    assert_eq!(sample(1, 1), Some(0));
    assert_eq!(sample(3, 10_000_000), Some(750_000));
    assert_eq!(sample(4, 1_000_000), Some(750_000));
    assert_eq!(sample(i32::MAX, 1_050_000), Some(1_000_000));
}

#[test]
fn preview_cache_reuses_pixel_allocation() {
    let mut frames = VecDeque::new();
    let pixels = vec![123_u8; 256 * 144 * 4];
    let allocation = pixels.as_ptr();
    let first = cached_frame(&mut frames, 0, || Some(pixels)).unwrap();
    let repeated = cached_frame(&mut frames, 0, || panic!("cache hit decoded again")).unwrap();
    assert_eq!(first.as_ref().as_ptr(), allocation);
    assert!(Arc::ptr_eq(&first, &repeated));
    assert_eq!(repeated.as_slice()[0], 123);
}

#[test]
fn preview_cache_evicts_oldest_entry_even_after_a_hit() {
    let mut frames = VecDeque::new();
    for bucket in 0..12 {
        cached_frame(&mut frames, bucket, || Some(vec![bucket as u8])).unwrap();
    }
    let oldest = cached_frame(&mut frames, 0, || panic!("oldest entry was not cached")).unwrap();
    cached_frame(&mut frames, 12, || Some(vec![12])).unwrap();
    assert_eq!(frames.len(), 12);
    assert!(cached_frame(&mut frames, 0, || None).is_none());
    let next = cached_frame(&mut frames, 1, || panic!("wrong entry evicted")).unwrap();
    assert_eq!(next.as_slice(), &[1]);
    // A queued UI completion remains valid even when the cache evicts its entry.
    assert_eq!(oldest.as_slice(), &[0]);
}

#[test]
fn preview_cache_failed_decode_neither_evicts_nor_caches() {
    let mut frames = VecDeque::new();
    for bucket in 0..12 {
        cached_frame(&mut frames, bucket, || Some(vec![bucket as u8])).unwrap();
    }
    assert!(cached_frame(&mut frames, 12, || None).is_none());
    assert_eq!(frames.len(), 12);
    let oldest = cached_frame(&mut frames, 0, || panic!("failure evicted an entry")).unwrap();
    assert_eq!(oldest.as_slice(), &[0]);
    let decoded = cached_frame(&mut frames, 12, || Some(vec![42])).unwrap();
    assert_eq!(decoded.as_slice(), &[42]);
}
