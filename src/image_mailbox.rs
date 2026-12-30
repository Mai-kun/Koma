//! Latest-request-wins decoding for gallery navigation. The early CLI
//! image and album covers use the same result channel, outside this worker.
use crate::{DecodeResult, files::FileVersion, prof, render};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct Request {
    path: PathBuf,
    generation: u64,
    page: Option<(u32, FileVersion)>,
}

pub(super) struct ImageMailbox {
    request: std::sync::Mutex<Option<Request>>,
    cond: std::sync::Condvar,
    generation: Arc<AtomicU64>,
    last_shown_gen: Arc<AtomicU64>,
}

fn decode_checked_page(
    path: &Path,
    index: u32,
    expected: FileVersion,
    decode: impl FnOnce() -> DecodeResult,
) -> DecodeResult {
    expected.verify(path)?;
    let result = decode();
    expected.verify(path)?;
    let image = result?;
    anyhow::ensure!(
        image.path == crate::router::media_path_text(path)?
            && image.file_version == Some(expected)
            && image.is_readonly_document()
            && image.is_archive() == crate::archive::is_archive_path(path)
            && image.page_index() == index,
        "Decoded document page does not match the request"
    );
    Ok(image)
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
                    let Request { path, generation, page } = {
                        let mut req = mailbox.request.lock().unwrap();
                        while req.is_none() {
                            req = mailbox.cond.wait(req).unwrap();
                        }
                        req.take().unwrap()
                    };
                    if !mailbox.is_current(generation) {
                        continue;
                    }
                    tracing::info!(target: "app", path = %path.display(), gen = generation, "Decoding image (mailbox)");
                    let result = match page {
                        Some((index, expected)) => decode_checked_page(&path, index, expected, || {
                            render::image_pass::decode_image_file_page(&path, index)
                        }),
                        None => render::image_pass::decode_image_file(&path),
                    };
                    prof::mark_once("decode: image completed");
                    if mailbox.is_current(generation) {
                        let _ = tx.send((generation, result));
                    }
                }
            })
            .expect("spawn image-decoder");
        image_mailbox
    }

    fn is_current(&self, generation: u64) -> bool {
        generation == self.generation.load(Ordering::SeqCst)
            && generation > self.last_shown_gen.load(Ordering::SeqCst)
    }

    pub(super) fn submit(&self, path: PathBuf) {
        self.enqueue(path, None);
    }

    /// Explicit document navigation (including return to page zero) bypasses the path cache.
    pub(super) fn submit_page(&self, path: PathBuf, index: u32, expected: FileVersion) -> u64 {
        self.enqueue(path, Some((index, expected)))
    }

    fn enqueue(&self, path: PathBuf, page: Option<(u32, FileVersion)>) -> u64 {
        let mut req = self.request.lock().unwrap();
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *req = Some(Request {
            path,
            generation,
            page,
        });
        self.cond.notify_one();
        generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_request_replaces_pending_request_and_invalidates_in_flight() {
        let mailbox = ImageMailbox {
            request: std::sync::Mutex::new(None),
            cond: std::sync::Condvar::new(),
            generation: Arc::new(AtomicU64::new(0)),
            last_shown_gen: Arc::new(AtomicU64::new(0)),
        };
        let first = mailbox.enqueue(PathBuf::from("first.tiff"), None);
        let second = mailbox.enqueue(PathBuf::from("second.tiff"), None);
        assert!(mailbox.is_current(second));
        assert!(!mailbox.is_current(first));
        let queued = mailbox.request.lock().unwrap().take().unwrap();
        assert_eq!(queued.path, PathBuf::from("second.tiff"));
        assert_eq!(queued.generation, second);
        mailbox.generation.fetch_add(1, Ordering::SeqCst);
        assert!(!mailbox.is_current(second));
    }

    #[test]
    fn version_gate_rejects_replaced_source_before_and_after_decode() {
        let dir = crate::files::test_dir();
        let path = dir.join("sample.tiff");
        std::fs::write(&path, b"first").unwrap();
        let expected = FileVersion::read(&path).unwrap();
        let result = decode_checked_page(&path, 1, expected, || {
            std::fs::write(&path, b"replacement").unwrap();
            Ok(Default::default())
        });
        assert!(result.is_err());
        let result = decode_checked_page(&path, 1, expected, || {
            panic!("must not decode a replaced file");
        });
        assert!(result.is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
