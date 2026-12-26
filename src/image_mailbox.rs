//! Latest-request-wins decoding for gallery navigation. The early CLI
//! image and album covers use the same result channel, outside this worker.
use crate::{DecodeResult, prof, render};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 1-слотовый mailbox для фонового декодирования изображений.
pub(super) struct ImageMailbox {
    request: std::sync::Mutex<Option<(PathBuf, u64)>>,
    cond: std::sync::Condvar,
    generation: Arc<AtomicU64>,
    last_shown_gen: Arc<AtomicU64>,
}

impl ImageMailbox {
    pub(super) fn start(
        generation: Arc<AtomicU64>,
        last_shown_gen: Arc<AtomicU64>,
        tx: crossbeam_channel::Sender<(u64, DecodeResult)>,
    ) -> Arc<Self> {
        let image_mailbox = Arc::new(ImageMailbox {
            request: std::sync::Mutex::new(None),
            cond: std::sync::Condvar::new(),
            generation,
            last_shown_gen,
        });
        let mailbox = Arc::clone(&image_mailbox);
        std::thread::Builder::new()
            .name("image-decoder".into())
            .spawn(move || {
                loop {
                    let (path, gen_id) = {
                        let mut req = mailbox.request.lock().unwrap();
                        while req.is_none() {
                            req = mailbox.cond.wait(req).unwrap();
                        }
                        req.take().unwrap()
                    };
                    if gen_id <= mailbox.last_shown_gen.load(Ordering::SeqCst) {
                        continue;
                    }
                    tracing::info!(target: "app", path = %path.display(), gen = gen_id, "декодирование изображения (mailbox)");
                    let result = render::image_pass::decode_image_file(&path);
                    prof::mark_once("decode: изображение декодировано (zune-image)");
                    if gen_id <= mailbox.last_shown_gen.load(Ordering::SeqCst) {
                        tracing::info!(target: "app", gen = gen_id, "кадр устарел во время декода, отбрасываем");
                        continue;
                    }
                    let _ = tx.send((gen_id, result));
                }
            })
            .expect("spawn image-decoder");
        image_mailbox
    }

    pub(super) fn submit(&self, path: PathBuf) {
        let gen_id = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut req = self.request.lock().unwrap();
            *req = Some((path, gen_id));
            self.cond.notify_one();
        }
    }
}
