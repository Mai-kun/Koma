//! One owned export operation. Progress is a single latest value and the
//! join handle carries the only completion, even if the window disappears.
use super::{Control, Input, caps::Caps};
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::{Arc, atomic::Ordering};
use std::thread::{self, JoinHandle};

#[derive(Debug)]
pub enum Completion {
    Ready(Box<Caps>),
    Selected(Input),
    Published(PathBuf),
    Destination(PathBuf),
    Dismissed,
}

pub struct Job {
    id: u64,
    ctl: Arc<Control>,
    worker: Option<JoinHandle<Result<Completion>>>,
}

impl Job {
    pub fn spawn(
        id: u64,
        work: impl FnOnce(&Control) -> Result<Completion> + Send + 'static,
    ) -> Result<Self> {
        let ctl = Arc::new(Control::default());
        let control = Arc::clone(&ctl);
        let worker = thread::Builder::new()
            .name("video-export".into())
            .spawn(move || {
                control.check()?;
                work(&control)
            })
            .context("Не удалось запустить поток экспорта")?;
        Ok(Self {
            id,
            ctl,
            worker: Some(worker),
        })
    }

    pub fn cancel(&self) {
        if let Some(worker) = &self.worker {
            self.ctl.cancel.store(true, Ordering::Release);
            // Wake the process wait loop so it can reap its own child.
            worker.thread().unpark();
        }
    }

    pub fn progress_us(&self) -> u64 {
        self.ctl.progress.load(Ordering::Relaxed)
    }

    pub fn done(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Call after done() in the event loop, or unconditionally at shutdown.
    /// Only the publisher knows whether cancellation preceded publication.
    pub fn finish(mut self) -> (u64, Result<Completion>) {
        let result = self
            .worker
            .take()
            .context("Нет потока экспорта")
            .and_then(|worker| {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("Сбой потока экспорта"))?
            });
        (self.id, result)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    #[test]
    fn dropping_a_running_job_cancels_and_joins_it() {
        let (ready, started) = sync_channel(0);
        let (exit, joined) = sync_channel(1);
        let job = Job::spawn(23, move |ctl| {
            ctl.progress.store(456, Ordering::Relaxed);
            ready.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while ctl.check().is_ok() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero());
                thread::park_timeout(remaining);
            }
            exit.send(()).unwrap();
            ctl.check()?;
            Ok(Completion::Dismissed)
        })
        .unwrap();
        started.recv().unwrap();
        assert!(!job.done());
        assert_eq!(job.progress_us(), 456);
        drop(job);
        joined.try_recv().unwrap();
    }

    #[test]
    fn late_cancel_preserves_the_publication_and_job_id() {
        let (published, committed) = sync_channel(0);
        let (release, wait) = sync_channel(0);
        let job = Job::spawn(31, move |_| {
            let result = Completion::Published("output.mp4".into());
            published.send(()).unwrap();
            wait.recv().unwrap();
            Ok(result)
        })
        .unwrap();
        committed.recv().unwrap();
        job.cancel();
        release.send(()).unwrap();
        let (id, result) = job.finish();
        assert_eq!(id, 31);
        assert!(
            matches!(result, Ok(Completion::Published(path)) if path == std::path::Path::new("output.mp4"))
        );
    }

    #[test]
    fn panic_is_a_failed_completion() {
        let job = Job::spawn(47, |_| panic!("worker failed")).unwrap();
        let (id, result) = job.finish();
        assert_eq!(id, 47);
        assert!(result.is_err());
    }
}
