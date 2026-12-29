//! Streaming composed RGBA canvases. Static PNG and WebP files still use zune.
//! Only the UI owner swaps pixels. The GL owner uploads on the next redraw.
use crate::{
    MainWindow,
    files::FileVersion,
    image_editor::ImageEditor,
    latest::latest_worker,
    render::{
        Renderer,
        image_pass::{self, DecodedImage, Pixels},
    },
};
use anyhow::{Result, ensure};
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use image::{
    AnimationDecoder, Frames, ImageDecoder, Limits,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    metadata::LoopCount,
};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    collections::VecDeque,
    io::{Cursor, Read},
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_SOURCE: usize = 64 << 20;
const MAX_CANVAS: u64 = 32 << 20;
const MAX_SIDE: u32 = 8192;
const HISTORY: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Gif,
    WebP,
    Apng,
}

fn detect(bytes: &[u8]) -> Option<Kind> {
    if bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a") {
        return Some(Kind::Gif);
    }
    if bytes.starts_with(b"RIFF")
        && bytes.get(8..16) == Some(b"WEBPVP8X")
        && bytes.get(20).is_some_and(|flags| flags & 2 != 0)
    {
        return Some(Kind::WebP);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut chunks = &bytes[8..];
        while let Some(header) = chunks.get(..8) {
            match &header[4..] {
                b"acTL" => return Some(Kind::Apng),
                b"IDAT" | b"IEND" => return None,
                _ => {}
            }
            let size = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
            chunks = chunks.get(size.checked_add(12)?..)?;
        }
    }
    None
}

// GIF's Netscape count specifies *repeats after* the initial play. image
// reports both a missing extension and an explicit infinite repeat as
// Infinite. Read the actual sub-blocks, never search the compressed payload.
fn gif_info(bytes: &[u8]) -> Option<(u32, bool)> {
    fn table(flags: u8) -> usize {
        if flags & 128 != 0 {
            6 << (flags & 7)
        } else {
            0
        }
    }
    let mut blocks = bytes.get(13 + table(*bytes.get(10)?)..)?;
    let mut plays = 1;
    let mut frame = false;
    loop {
        match blocks.first()? {
            0x3b => return frame.then_some((plays, false)),
            0x21 => {
                if (blocks.starts_with(b"\x21\xff\x0bNETSCAPE2.0\x03\x01")
                    || blocks.starts_with(b"\x21\xff\x0bANIMEXTS1.0\x03\x01"))
                    && let Some(n) = blocks.get(16..18)
                {
                    let repeats = u16::from_le_bytes([n[0], n[1]]);
                    plays = if repeats == 0 {
                        0
                    } else {
                        1 + u32::from(repeats)
                    };
                }
                blocks = blocks.get(2..)?;
            }
            0x2c => {
                if frame {
                    return Some((plays, true));
                }
                frame = true;
                blocks = blocks.get(11 + table(*blocks.get(9)?)..)?;
            }
            _ => return None,
        }
        loop {
            let len = usize::from(*blocks.first()?);
            blocks = blocks.get(1 + len..)?;
            if len == 0 {
                break;
            }
        }
    }
}

fn check_canvas((w, h): (u32, u32)) -> Result<()> {
    ensure!(
        w > 0
            && h > 0
            && w <= MAX_SIDE
            && h <= MAX_SIDE
            && u64::from(w) * u64::from(h) * 4 <= MAX_CANVAS,
        "Кадр анимации слишком велик или имеет неверный размер"
    );
    Ok(())
}

// image-webp validates ANMF against the canvas, but its lossy VP8
// decoder allocates from the nested keyframe dimensions first.
fn validate_webp_frames(bytes: &[u8]) -> Option<()> {
    fn chunk(bytes: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
        let size = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
        let body = bytes.get(8..)?;
        Some((
            &bytes[..4],
            body.get(..size)?,
            body.get(size.checked_add(size % 2)?..)?,
        ))
    }
    fn side(b: &[u8]) -> u32 {
        u32::from_le_bytes([b[0], b[1], b[2], 0]) + 1
    }
    let mut rest = bytes.get(12..)?;
    while !rest.is_empty() {
        let (tag, body, next) = chunk(rest)?;
        rest = next;
        if tag != b"ANMF" {
            continue;
        }
        let (mut codec, mut frame, after) = chunk(body.get(16..)?)?;
        if codec == b"ALPH" {
            (codec, frame, _) = chunk(after)?;
        }
        if codec == b"VP8 " {
            let dims = frame.get(6..10)?;
            let w = u16::from_le_bytes([dims[0], dims[1]]) & 0x3fff;
            let h = u16::from_le_bytes([dims[2], dims[3]]) & 0x3fff;
            if u32::from(w) != side(&body[6..9]) || u32::from(h) != side(&body[9..12]) {
                return None;
            }
        }
    }
    Some(())
}

fn count(value: LoopCount) -> u32 {
    match value {
        LoopCount::Infinite => 0,
        LoopCount::Finite(n) => n.get(),
    }
}

struct Sequence<'a> {
    frames: Frames<'a>,
    plays: u32, // zero denotes an explicit infinite loop
    animated: bool,
    format: &'static str,
}

fn sequence(bytes: &[u8], kind: Kind) -> Result<Sequence<'_>> {
    ensure!(bytes.len() <= MAX_SOURCE, "Файл анимации превышает 64 МиБ");
    let source = Cursor::new(bytes);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_CANVAS * 4);
    let (frames, plays, animated, format) = match kind {
        Kind::Gif => {
            let mut gif = GifDecoder::new(source)?;
            check_canvas(gif.dimensions())?;
            gif.set_limits(limits)?;
            let (plays, animated) =
                gif_info(bytes).ok_or_else(|| anyhow::anyhow!("Повреждённая структура GIF"))?;
            (gif.into_frames(), plays, animated, "GIF")
        }
        Kind::WebP => {
            ensure!(
                validate_webp_frames(bytes).is_some(),
                "Повреждённые кадры WebP"
            );
            let webp = WebPDecoder::new(source)?;
            check_canvas(webp.dimensions())?;
            ensure!(webp.has_animation(), "Нет анимации WebP");
            let plays = count(webp.loop_count());
            (webp.into_frames(), plays, true, "WebP · анимация")
        }
        Kind::Apng => {
            let png = PngDecoder::with_limits(source, limits)?;
            check_canvas(png.dimensions())?;
            ensure!(png.is_apng()?, "Нет анимации PNG");
            ensure!(
                bytes.get(24) != Some(&16),
                "Для APNG поддерживается глубина до 8 бит на канал"
            );
            let apng = png.apng()?;
            let plays = count(apng.loop_count());
            (apng.into_frames(), plays, true, "APNG")
        }
    };
    Ok(Sequence {
        frames,
        plays,
        animated,
        format,
    })
}

fn hold(frame: &image::Frame) -> Duration {
    let ms = Duration::from(frame.delay());
    // A zero delay must not turn a single-frame loop into busy work.
    if ms.is_zero() {
        Duration::from_millis(10)
    } else {
        ms.max(Duration::from_millis(1))
    }
}

pub(crate) fn first_frame(bytes: &[u8], label: &str) -> Result<Option<DecodedImage>> {
    let Some(kind) = detect(bytes) else {
        return Ok(None);
    };
    let mut source = sequence(bytes, kind)?;
    let frame = source
        .frames
        .next()
        .ok_or_else(|| anyhow::anyhow!("Нет первого кадра"))??;
    let delay = hold(&frame);
    let (w, h) = frame.buffer().dimensions();
    let mut img = image_pass::from_pixels(
        label,
        w,
        h,
        Pixels::U8(frame.into_buffer().into_raw()),
        source.format,
        true,
    )?;
    if source.animated {
        img.meta.animation_delay = Some(delay)
    }
    if let Some(value) = crate::media::exif::orientation(bytes) {
        image_pass::apply_exif_orientation(&mut img, value);
    }
    Ok(Some(img))
}

struct Picture {
    number: usize,
    delay: Duration,
    image: DecodedImage,
}

type Message = Result<Option<Picture>>;

struct Job {
    path: String,
    version: FileVersion,
    replay: bool,
    output: Sender<Message>,
    ui: slint::Weak<MainWindow>,
}

impl Job {
    fn send(&self, msg: Message) -> bool {
        self.output.send(msg).is_ok()
            && self
                .ui
                .upgrade_in_event_loop(|ui| ui.invoke_animation_ready())
                .is_ok()
    }
    fn decode(&self) -> Result<()> {
        let path = Path::new(&self.path);
        self.version.verify(path)?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(MAX_SOURCE as u64 + 1)
            .read_to_end(&mut bytes)?;
        self.version.verify(path)?;
        let kind = detect(&bytes).ok_or_else(|| anyhow::anyhow!("Источник анимации изменился"))?;
        let orientation = crate::media::exif::orientation(&bytes);
        let mut play = 0u32;
        loop {
            let sequence = sequence(&bytes, kind)?;
            let mut seen = 0;
            for (index, frame) in sequence.frames.enumerate() {
                let frame = frame?;
                seen += 1;
                // The normal still pipeline has already presented frame one.
                if !self.replay && play == 0 && index == 0 {
                    continue;
                }
                let delay = hold(&frame);
                let (width, height) = frame.buffer().dimensions();
                let mut image = DecodedImage {
                    width,
                    height,
                    pixels: Arc::new(Pixels::U8(frame.into_buffer().into_raw())),
                    ..Default::default()
                };
                if let Some(value) = orientation {
                    image_pass::apply_exif_orientation(&mut image, value);
                }
                image.hist_thumb =
                    image_pass::make_hist_thumb(&image.pixels, image.width, image.height);
                image.bg_thumb =
                    image_pass::make_bg_thumb(&image.pixels, image.width, image.height);
                if !self.send(Ok(Some(Picture {
                    number: index + 1,
                    delay,
                    image,
                }))) {
                    return Ok(());
                }
            }
            play = play.saturating_add(1);
            if seen < 2 || play == sequence.plays {
                break;
            }
        }
        self.send(Ok(None));
        Ok(())
    }
}

struct Session {
    generation: u64,
    rx: Receiver<Message>,
    cache: VecDeque<Picture>,
    cursor: usize,
    paused: bool,
    deadline: Option<Instant>,
    remaining: Duration,
    step: bool,
    ended: bool,
}

impl Session {
    fn remember(&mut self, frame: Picture) {
        let cap = (MAX_CANVAS / (4 * u64::from(frame.image.width) * u64::from(frame.image.height)))
            .clamp(2, HISTORY as u64) as usize;
        if self.cache.len() >= cap {
            self.cache.pop_front();
        }
        self.cache.push_back(frame);
        self.cursor = self.cache.len() - 1;
    }
}

struct Controls {
    generation: Arc<AtomicU64>,
    renderer: Rc<RefCell<Renderer>>,
    editor: Rc<RefCell<ImageEditor>>,
    ui: slint::Weak<MainWindow>,
    timer: slint::Timer,
    active: RefCell<Option<Session>>,
    submit: Box<dyn Fn(Job)>,
}

impl Controls {
    fn stop(&self, ui: &MainWindow) {
        self.timer.stop();
        // Dropping the receiver unblocks a paused decoder. A stale UI
        // notification can only pump the current generation's receiver.
        self.active.borrow_mut().take();
        ui.set_animation_active(false);
        ui.set_animation_playing(false);
    }

    fn start(self: &Rc<Self>, ui: &MainWindow, replay: bool) {
        self.stop(ui);
        let Some(snapshot) = self.renderer.borrow().image_pass().edit_snapshot() else {
            return;
        };
        let image = snapshot.img;
        let (Some(delay), Some(version)) = (image.meta.animation_delay, image.file_version) else {
            return;
        };
        let (output, rx) = crossbeam_channel::bounded(1);
        let path = image.path.clone();
        let mut session = Session {
            generation: self.generation.load(Ordering::Acquire),
            rx,
            cache: VecDeque::new(),
            cursor: 0,
            paused: false,
            deadline: None,
            remaining: delay,
            step: false,
            ended: false,
        };
        if !replay {
            session.remember(Picture {
                number: 1,
                delay,
                image,
            });
        }
        ui.set_animation_active(true);
        ui.set_animation_playing(true);
        ui.set_animation_previous(false);
        ui.set_animation_number(1);
        if !replay {
            self.schedule(&mut session, delay);
        }
        self.active.replace(Some(session));
        (self.submit)(Job {
            path,
            version,
            replay,
            output,
            ui: ui.as_weak(),
        });
    }

    fn schedule(self: &Rc<Self>, s: &mut Session, delay: Duration) {
        s.remaining = delay;
        if s.paused {
            return;
        }
        s.deadline = Some(Instant::now() + delay);
        let owner = Rc::downgrade(self);
        self.timer.start(
            slint::TimerMode::SingleShot,
            delay.max(Duration::from_millis(1)),
            move || {
                if let Some(ctrl) = owner.upgrade() {
                    ctrl.pump();
                }
            },
        );
    }

    fn blocked(&self, ui: &MainWindow) -> bool {
        let Ok(ed) = self.editor.try_borrow() else {
            return true;
        };
        ed.is_dirty()
            || ed.is_busy()
            || ui.get_can_undo()
            || ui.get_can_redo()
            || ui.get_crop_open()
            || ui.get_resize_open()
            || ui.get_color_open()
            || ui.get_save_open()
            || ui.get_rename_open()
            || ui.get_compare_active()
            || ui.get_overwrite_open()
            || ui.get_unsaved_open()
            || ui.get_eyedropper_active()
    }

    fn action(self: &Rc<Self>, delta: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.blocked(&ui) {
            return;
        }
        let mut active = self.active.borrow_mut();
        let Some(s) = active.as_mut() else { return };
        if delta == 0 && s.ended && s.cursor + 1 == s.cache.len() {
            drop(active);
            self.start(&ui, true);
            return;
        }
        if let Some(at) = s.deadline.take() {
            s.remaining = at.saturating_duration_since(Instant::now());
        }
        self.timer.stop();
        s.paused = delta != 0 || !s.paused;
        ui.set_animation_playing(!s.paused);
        s.step = delta > 0;
        if delta < 0 && s.cursor > 0 {
            s.cursor -= 1;
            self.present(&ui, s);
        } else if !s.paused && !s.remaining.is_zero() {
            let remaining = s.remaining;
            self.schedule(s, remaining);
        } else if s.step || !s.paused {
            drop(active);
            self.pump();
        }
    }

    fn present(self: &Rc<Self>, ui: &MainWindow, s: &mut Session) {
        let current = &s.cache[s.cursor];
        let delay = current.delay;
        self.renderer
            .borrow_mut()
            .image_pass_mut()
            .animation_frame(&current.image);
        ui.set_animation_previous(s.cursor > 0);
        ui.set_animation_number(current.number as i32);
        tracing::debug!(target:"animation",frame=current.number,?delay,"animation frame");
        ui.window().request_redraw();
        self.schedule(s, delay);
    }

    fn pump(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut active = self.active.borrow_mut();
        let Some(s) = active.as_mut() else { return };
        if s.generation != self.generation.load(Ordering::Acquire) || ui.get_media_mode() != 1 {
            drop(active);
            self.stop(&ui);
            return;
        }
        if s.paused && !s.step {
            return;
        }
        if self.blocked(&ui) {
            self.timer.stop();
            s.paused = true;
            s.step = false;
            s.deadline = None;
            ui.set_animation_playing(false);
            return;
        }
        if let Some(at) = s.deadline.take() {
            let remaining = at.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                self.schedule(s, remaining);
                return;
            }
        }
        s.remaining = Duration::ZERO;
        if s.cursor + 1 < s.cache.len() {
            s.cursor += 1;
        } else {
            match s.rx.try_recv() {
                Ok(Ok(Some(frame))) => s.remember(frame),
                Err(TryRecvError::Empty) => return,
                end => {
                    match end {
                        Ok(Err(err)) => {
                            ui.set_status_text(format!("Ошибка анимации: {err}").into())
                        }
                        Err(_) if !s.ended => {
                            ui.set_status_text("Не удалось продолжить анимацию".into())
                        }
                        _ => {}
                    }
                    s.ended = true;
                    s.paused = true;
                    s.step = false;
                    ui.set_animation_playing(false);
                    return;
                }
            }
        }
        s.step = false;
        self.present(&ui, s);
    }
}

pub(crate) fn install(
    ui: &MainWindow,
    renderer: Rc<RefCell<Renderer>>,
    editor: Rc<RefCell<ImageEditor>>,
    generation: Arc<AtomicU64>,
) {
    let ctrl = Rc::new(Controls {
        generation,
        renderer,
        editor,
        ui: ui.as_weak(),
        timer: slint::Timer::default(),
        active: RefCell::new(None),
        submit: Box::new(latest_worker("animation", |job: Job| {
            if let Err(error) = job.decode() {
                job.send(Err(error));
            }
        })),
    });
    let owner = ctrl.clone();
    ui.on_animation_source(move |open| {
        if let Some(ui) = owner.ui.upgrade() {
            if open {
                owner.start(&ui, false)
            } else {
                owner.stop(&ui)
            }
        }
    });
    let owner = ctrl.clone();
    ui.on_animation_ready(move || owner.pump());
    ui.on_animation_action(move |delta| ctrl.action(delta));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gif(repeat: Option<u16>, n: usize) -> Vec<u8> {
        let mut b = b"GIF89a\x02\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff".to_vec();
        if let Some(repeat) = repeat {
            b.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01");
            b.extend_from_slice(&repeat.to_le_bytes());
            b.push(0);
        }
        // Single white pixel over transparent, dispose to background.
        for i in 0..n {
            let x = (i % 2) as u8;
            b.extend_from_slice(&[
                0x21,
                0xf9,
                4,
                9,
                2 + 9 * x,
                0,
                0,
                0,
                0x2c,
                x,
                0,
                0,
                0,
                1,
                0,
                1,
                0,
                0,
                2,
                2,
                0x4c,
                1,
                0,
            ]);
        }
        b.push(0x3b);
        b
    }

    #[test]
    fn gif_variable_delay_clear_and_loops() {
        for (repeat, plays) in [(None, 1), (Some(0), 0), (Some(2), 3)] {
            let data = gif(repeat, 2);
            let mut s = sequence(&data, Kind::Gif).unwrap();
            assert!(s.animated);
            assert_eq!(s.plays, plays);
            for (x, ms) in [(0, 20), (1, 110)] {
                let frame = s.frames.next().unwrap().unwrap();
                assert_eq!(hold(&frame), Duration::from_millis(ms));
                assert_eq!(frame.buffer().get_pixel(x, 0).0, [255; 4]);
                assert_eq!(frame.buffer().get_pixel(1 - x, 0).0[3], 0);
            }
            assert!(s.frames.next().is_none());
        }
    }

    #[test]
    fn animated_png_blend_and_restore_previous() {
        // 2x1 RGBA. A red pixel, then green at x=1 with disposal
        // Previous, then opaque blue OVER at x=0. Two plays.
        let data = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 244, 34, 127, 138, 0, 0, 0, 8, 97, 99, 84, 76, 0, 0, 0, 3, 0, 0, 0, 2,
            32, 227, 219, 236, 0, 0, 0, 26, 102, 99, 84, 76, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 40, 3, 232, 0, 0, 141, 43, 80, 44, 0, 0, 0, 17, 73, 68, 65, 84,
            120, 156, 99, 248, 207, 192, 240, 159, 129, 129, 129, 1, 0, 12, 252, 1, 255, 253, 45,
            119, 109, 0, 0, 0, 26, 102, 99, 84, 76, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1,
            0, 0, 0, 0, 0, 80, 3, 232, 2, 0, 143, 20, 42, 29, 0, 0, 0, 17, 102, 100, 65, 84, 0, 0,
            0, 2, 120, 156, 99, 96, 248, 207, 240, 31, 0, 4, 1, 1, 255, 98, 231, 233, 156, 0, 0, 0,
            26, 102, 99, 84, 76, 0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            120, 3, 232, 0, 1, 23, 140, 16, 229, 0, 0, 0, 17, 102, 100, 65, 84, 0, 0, 0, 4, 120,
            156, 99, 96, 96, 248, 255, 31, 0, 3, 2, 1, 255, 13, 185, 238, 97, 0, 0, 0, 0, 73, 69,
            78, 68, 174, 66, 96, 130,
        ];
        let mut s = sequence(data, detect(data).unwrap()).unwrap();
        assert_eq!(s.plays, 2);
        for (ms, rgba) in [
            (40, [255, 0, 0, 255, 0, 0, 0, 0]),
            (80, [255, 0, 0, 255, 0, 255, 0, 255]),
            (120, [0, 0, 255, 255, 0, 0, 0, 0]),
        ] {
            let frame = s.frames.next().unwrap().unwrap();
            assert_eq!(hold(&frame), Duration::from_millis(ms));
            assert_eq!(frame.buffer().as_raw(), &rgba);
        }
        assert!(s.frames.next().is_none());
    }

    #[test]
    fn animated_webp_lossless_alpha_and_duration() {
        fn chunk(out: &mut Vec<u8>, name: &[u8; 4], bytes: &[u8]) {
            out.extend_from_slice(name);
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
            if bytes.len() % 2 == 1 {
                out.push(0);
            }
        }
        let frames = [
            (33, [255, 0, 0, 255, 0, 0, 0, 0]),
            (67, [0, 0, 0, 0, 0, 255, 0, 255]),
        ];
        let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
        chunk(&mut bytes, b"VP8X", &[0x12, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
        chunk(&mut bytes, b"ANIM", &[0, 0, 0, 0, 2, 0]);
        for (ms, rgba) in frames {
            let mut data = Vec::new();
            image::codecs::webp::WebPEncoder::new_lossless(&mut data)
                .encode(&rgba, 2, 1, image::ExtendedColorType::Rgba8)
                .unwrap();
            assert_eq!(&data[12..16], b"VP8L");
            let mut payload = vec![0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, ms, 0, 0, 2];
            payload.extend_from_slice(&data[12..]);
            chunk(&mut bytes, b"ANMF", &payload);
        }
        let size = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        let mut s = sequence(&bytes, detect(&bytes).unwrap()).unwrap();
        assert_eq!(s.plays, 2);
        for (ms, rgba) in frames {
            let frame = s.frames.next().unwrap().unwrap();
            assert_eq!(hold(&frame), Duration::from_millis(ms.into()));
            assert_eq!(frame.buffer().as_raw(), &rgba);
        }
        assert!(s.frames.next().is_none());
    }

    #[test]
    fn bound_history_on_long_gif() {
        let mut s = Session {
            generation: 0,
            rx: crossbeam_channel::never(),
            cache: VecDeque::new(),
            cursor: 0,
            paused: false,
            deadline: None,
            remaining: Duration::ZERO,
            step: false,
            ended: false,
        };
        let data = gif(None, 10000);
        for (i, frame) in sequence(&data, Kind::Gif).unwrap().frames.enumerate() {
            let frame = frame.unwrap();
            let delay = hold(&frame);
            let image = DecodedImage {
                width: 2,
                height: 1,
                pixels: Arc::new(Pixels::U8(frame.into_buffer().into_raw())),
                ..Default::default()
            };
            s.remember(Picture {
                number: i + 1,
                delay,
                image,
            });
            assert!(s.cache.len() <= HISTORY);
        }
        assert_eq!(s.cache[s.cursor].number, 10000);
    }

    #[test]
    fn absent_animation_and_invalid_headers() {
        assert_eq!(detect(b"\x89PNG\r\n\x1a\n\0\0\0\x04IDATacTL"), None);
        assert_eq!(detect(b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\x10"), None);
        let img = first_frame(&gif(None, 1), "test").unwrap().unwrap();
        assert_eq!(img.meta.animation_delay, None);
        assert!(first_frame(b"GIF89a", "test").is_err());
        let mut oversized = gif(None, 2);
        oversized[6..10].fill(0xff);
        assert!(first_frame(&oversized, "test").is_err());
        assert!(check_canvas((8192, 8192)).is_err());
        assert!(check_canvas((4096, 2048)).is_ok());
        let frame = image::Frame::new(image::RgbaImage::new(1, 1));
        assert_eq!(hold(&frame), Duration::from_millis(10));
    }
}
