//! Only the worker that spawned a tool can stop it. No shell or shared PID list.
use super::Control;
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{self, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn capture(
    cmd: &mut Command,
    ctl: &Control,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    run(cmd, ctl, None, limit, timeout)
}

pub(super) fn encode(
    cmd: &mut Command,
    file: &File,
    ctl: &Control,
    timeout: Duration,
) -> Result<()> {
    cmd.args(["-progress", "pipe:2", "-nostats", "fd:"]);
    run(cmd, ctl, Some(file), 0, timeout)?;
    Ok(())
}

// Declare *inside* the thread scope. On early return, including reader launch
// failures, close the pipe writers by stopping the child before joining readers.
struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn run(
    cmd: &mut Command,
    ctl: &Control,
    file: Option<&File>,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    ctl.check()?;
    let stdout = match file {
        Some(file) => Stdio::from(file.try_clone()?),
        None => Stdio::piped(),
    };
    let failed = AtomicBool::new(false);
    thread::scope(|scope| {
        let started = Instant::now();
        let spawned = cmd
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn();
        // A reusable Command otherwise holds another writable stage handle.
        cmd.stdout(Stdio::null());
        let mut child = Owned(spawned.context("Не удалось запустить FFmpeg или ffprobe")?);
        let err = child.0.stderr.take().context("Нет канала диагностики")?;
        let errors = thread::Builder::new().spawn_scoped(scope, || {
            diagnostics(err, file.map(|_| &ctl.progress))
                .inspect_err(|_| failed.store(true, Ordering::Release))
        })?;
        let output = child
            .0
            .stdout
            .take()
            .map(|out| {
                thread::Builder::new().spawn_scoped(scope, || {
                    bounded(out, limit).inspect_err(|_| failed.store(true, Ordering::Release))
                })
            })
            .transpose()?;

        let status = loop {
            ctl.check()?;
            if failed.load(Ordering::Acquire) {
                break None;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            ensure!(
                !remaining.is_zero(),
                "Превышено время ожидания FFmpeg или ffprobe"
            );
            if let Some(status) = child.0.try_wait()? {
                break Some(status);
            }
            thread::park_timeout(remaining.min(Duration::from_millis(40)));
        };
        drop(child);
        let log = errors
            .join()
            .map_err(|_| anyhow::anyhow!("Сбой чтения диагностики"))??;
        let bytes = match output {
            Some(handle) => handle
                .join()
                .map_err(|_| anyhow::anyhow!("Сбой чтения результата"))??,
            None => Vec::new(),
        };
        let status = status.context("Ошибка чтения данных процесса")?;
        ensure!(
            status.success(),
            "FFmpeg/ffprobe ({status}): {}",
            log.trim()
        );
        Ok(bytes)
    })
}

fn bounded(out: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    out.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "Слишком большой ответ FFmpeg или ffprobe"
    );
    Ok(bytes)
}

const TAIL: usize = 8192;

fn diagnostics(mut err: impl Read, progress: Option<&AtomicU64>) -> io::Result<String> {
    let mut tail = Vec::with_capacity(TAIL);
    let mut chunk = [0; 4096];
    let mut line = Vec::with_capacity(64);
    loop {
        let n = match err.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        tail.drain(..(tail.len() + n).saturating_sub(TAIL));
        tail.extend_from_slice(&chunk[..n]);
        if let Some(clock) = progress {
            for &byte in &chunk[..n] {
                if matches!(byte, b'\r' | b'\n') {
                    if line.len() < 64
                        && let Some(value) = line.strip_prefix(b"out_time_us=")
                        && let Ok(text) = std::str::from_utf8(value)
                        && let Ok(us) = text.parse::<u64>()
                    {
                        clock.fetch_max(us, Ordering::Relaxed);
                    }
                    line.clear();
                } else if line.len() < 64 {
                    line.push(byte);
                }
            }
        }
    }
    Ok(String::from_utf8_lossy(&tail).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_and_split_progress_records() {
        let clock = AtomicU64::new(0);
        let mut log = vec![b'x'; 3 * TAIL - 4];
        log.extend_from_slice(
            b"\nout_time_us=350000\r\r\nout_time_us=N/A\nout_time_us=-1\nout_time_us=34\nerror",
        );
        let text = diagnostics(&log[..], Some(&clock)).unwrap();
        assert_eq!(text.len(), TAIL);
        assert!(text.ends_with("error"));
        assert_eq!(clock.load(Ordering::Relaxed), 350000);
    }

    #[test]
    fn capture_rejects_truncation() {
        assert_eq!(bounded(&b"data"[..], 4).unwrap(), b"data");
        assert!(bounded(&b"data!"[..], 4).is_err());
    }

    #[test]
    fn cancel_prevents_launch() {
        let ctl = Control {
            cancel: true.into(),
            progress: 0.into(),
        };
        let error = capture(&mut Command::new(""), &ctl, 0, Duration::ZERO).unwrap_err();
        assert_eq!(error.to_string(), ctl.check().unwrap_err().to_string());
    }

    #[test]
    fn timeout_and_capture_real_child() {
        // Only enumerate tests. This never runs the application or another test.
        let ctl = Control::default();
        let mut cmd = super::super::command(&std::env::current_exe().unwrap());
        cmd.arg("--list");
        let error = capture(&mut cmd, &ctl, 1024 * 1024, Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("время ожидания"));
        let listing = capture(&mut cmd, &ctl, 1024 * 1024, Duration::from_secs(30)).unwrap();
        assert!(String::from_utf8_lossy(&listing).contains("timeout_and_capture_real_child"));
    }
}
