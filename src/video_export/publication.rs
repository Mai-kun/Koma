//! Write exclusively through a reserved sibling handle. The path passed to
//! the read-only verifier belongs to the stage until publication succeeds.
use super::{Audio, Control, Request, Sub};
use crate::files::StagedFile;
use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Check the syntax before any metadata lookup or FFmpeg invocation. A
/// drive path can still reside on a mapped drive or traverse a junction.
pub(super) fn local(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && path.file_name().is_some(),
        "Укажите полный путь к локальному файлу"
    );
    #[cfg(unix)]
    ensure!(
        !path.as_os_str().as_encoded_bytes().starts_with(b"//"),
        "Сетевые пути не поддерживаются"
    );
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut parts = path.components();
        ensure!(
            matches!(parts.next(), Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "Сетевые пути и устройства не поддерживаются"
        );
        for part in parts {
            if let Component::Normal(name) = part {
                ensure!(
                    name.to_str().is_some_and(windows_name),
                    "Недопустимое имя файла или папки"
                );
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn windows_name(name: &str) -> bool {
    // DOS device aliases remain reserved with an extension or a space
    // before the first dot. Windows also accepts superscript 1, 2 and 3.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    crate::files::valid_file_name(name)
        && !name.contains(['*', '?', '"', '<', '>', '|'])
        && !name.chars().any(|c| c < ' ')
        && !matches!(
            stem.as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$" | "CLOCK$"
        )
        && !port
            .is_some_and(|s| matches!(s.as_bytes(), [b'0'..=b'9']) || matches!(s, "¹" | "²" | "³"))
}

impl Request {
    pub(super) fn verify_inputs(&self) -> Result<()> {
        self.source.verify()?;
        for row in &self.audio {
            if let Audio::External(input) = &row.source {
                input.verify()?;
            }
        }
        for row in &self.subtitles {
            if let Sub::External(input) = &row.source {
                input.verify()?;
            }
        }
        Ok(())
    }
}

pub(super) fn publish(
    req: &Request,
    ctl: &Control,
    write: impl FnOnce(&File) -> Result<()>,
    inspect: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    ctl.check()?;
    req.verify_inputs()?;
    let target = &req.destination;
    local(target)?;
    // Reject dangling symlinks too. Only the exclusive rename below is
    // authoritative if another writer races this early diagnostic.
    match fs::symlink_metadata(target) {
        Ok(_) => bail!("Файл уже существует. Выберите новое имя"),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("Не удалось проверить путь сохранения"),
    }

    #[cfg(target_os = "linux")]
    StagedFile::probe_publication(target).context(
        "Не удалось безопасно сохранить файл без перезаписи. Выберите другую папку с поддержкой RENAME_NOREPLACE",
    )?;

    let mut path = PathBuf::new();
    let mut stage = StagedFile::write(target, |file, sibling| {
        ctl.check()?;
        path = sibling.to_owned();
        write(file)?;
        ctl.check()?;
        ensure!(file.metadata()?.len() > 0, "FFmpeg создал пустой файл");
        Ok(())
    })?;
    ctl.check()?;
    inspect(&path)?;
    req.verify_inputs()?;
    ctl.check()?;
    stage
        .publish_new(target)
        .context("Не удалось сохранить новый файл")?;
    // Once the rename succeeds, a later cancel cannot undo this result.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{AudioTrack, Input, SubtitleMode, SubtitleTrack, test_request};
    use super::*;
    use std::io::Write;
    use std::sync::atomic::Ordering;

    fn fixture() -> (PathBuf, Request) {
        let dir = crate::files::test_dir();
        let source = dir.join("Кадр [3].mp4");
        fs::write(&source, b"source").unwrap();
        (dir, test_request(&source))
    }

    fn output(mut file: &File) -> Result<()> {
        file.write_all(b"result")?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_publication_never_uses_the_selected_destination() {
        let (dir, req) = fixture();
        fs::write(&req.destination, b"existing").unwrap();
        StagedFile::probe_publication(&req.destination).unwrap();
        assert_eq!(fs::read(&req.destination).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires KOMA_TEST_V9FS pointing at a disposable WSL mount without RENAME_NOREPLACE"]
    fn unsupported_mount_rejects_before_encoding() -> Result<()> {
        let root = PathBuf::from(std::env::var_os("KOMA_TEST_V9FS").context("KOMA_TEST_V9FS")?);
        ensure!(root.is_absolute(), "Expected an absolute test directory");
        let scratch = root.join(format!("publication-test-{}", std::process::id()));
        fs::create_dir(&scratch)?;
        let (dir, mut req) = fixture();
        req.destination = scratch.join("movie.mp4");
        let error = publish(
            &req,
            &Control::default(),
            |_| panic!("unexpected encode"),
            |_| panic!("unexpected inspection"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("RENAME_NOREPLACE"));
        let cause = error.downcast_ref::<std::io::Error>().unwrap();
        assert!(matches!(
            cause.raw_os_error(),
            Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ENOSYS)
        ));
        assert_eq!(fs::read(&req.source.path)?, b"source");
        fs::remove_dir(scratch)?;
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reject_remote_and_relative_paths() {
        for path in [
            "https://example.test/x",
            "file:video.mp4",
            "clip.mp4",
            "//host/share/x",
        ] {
            assert!(local(Path::new(path)).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn reject_windows_device_aliases_and_streams() {
        for path in [
            r"\\.\NUL",
            r"\\?\UNC\server\folder\file.mp4",
            r"C:\media\source.mp4:other.mp4",
            r"C:\media\Aux.mp4",
            r"C:\COM¹ .mp4",
            r"C:\lpt9\clip.mp4",
            r"C:\media\clip.mp4.",
        ] {
            assert!(local(Path::new(path)).is_err(), "{path}");
        }
        local(Path::new(r"C:\media\COM10's [фильм].mp4")).unwrap();
    }

    #[test]
    fn cancel_during_inspection_removes_stage_and_late_cancel_keeps_output() {
        let (dir, req) = fixture();
        let ctl = Control::default();
        let inspect = |path: &Path| {
            assert_eq!(fs::read(path)?, b"result");
            assert!(!req.destination.exists());
            ctl.cancel.store(true, Ordering::Release);
            Ok(())
        };
        assert!(publish(&req, &ctl, output, inspect).is_err());
        assert!(ctl.cancel.load(Ordering::Acquire));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let next = Control::default();
        publish(&req, &next, output, |_| Ok(())).unwrap();
        next.cancel.store(true, Ordering::Release);
        assert_eq!(fs::read(&req.destination).unwrap(), b"result");
        assert_eq!(fs::read(&req.source.path).unwrap(), b"source");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn racing_destination_is_preserved_and_existing_entry_prevents_encode() {
        let (dir, req) = fixture();
        let ctl = Control::default();
        let race = |_: &Path| {
            fs::write(&req.destination, b"racer")?;
            Ok(())
        };
        assert!(publish(&req, &ctl, output, race).is_err());
        assert!(publish(&req, &ctl, |_| panic!("unexpected write"), |_| Ok(())).is_err());
        assert_eq!(fs::read(&req.destination).unwrap(), b"racer");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn sharing_denial_during_publication_preserves_input() {
        use std::os::windows::fs::OpenOptionsExt;
        let (dir, req) = fixture();
        let mut reader = None;
        let result = publish(&req, &Control::default(), output, |path| {
            // Share read access for identity checks but deny renaming.
            reader = Some(File::options().read(true).share_mode(1).open(path)?);
            Ok(())
        });
        assert!(reader.is_some());
        assert!(result.is_err());
        assert!(!req.destination.exists());
        assert_eq!(fs::read(&req.source.path).unwrap(), b"source");
        // The lock can also deny temporary-file cleanup until released.
        drop(reader);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_counts_as_an_existing_destination() {
        let (dir, req) = fixture();
        std::os::unix::fs::symlink("missing.mp4", &req.destination).unwrap();
        assert!(
            publish(
                &req,
                &Control::default(),
                |_| panic!("unexpected write"),
                |_| Ok(())
            )
            .is_err()
        );
        assert_eq!(
            fs::read_link(&req.destination).unwrap(),
            Path::new("missing.mp4")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_or_sidecar_changed_during_verification_blocks_publication() {
        let (dir, mut req) = fixture();
        let audio = [dir.join("first.wav"), dir.join("second.wav")];
        let subtitles = [dir.join("first.srt"), dir.join("second.srt")];
        for path in audio.iter().chain(&subtitles) {
            fs::write(path, b"fixture").unwrap();
        }
        // Every external input, including a non-first row and the burn source,
        // participates in final file-version verification.
        for changed in audio.iter().chain(&subtitles).chain([&req.source.path]) {
            req.audio = audio
                .iter()
                .map(|path| AudioTrack {
                    source: Audio::External(Input::read(path.clone()).unwrap()),
                    offset_ms: 0,
                    kbps: 128,
                })
                .collect();
            req.subtitles = subtitles
                .iter()
                .enumerate()
                .map(|(i, path)| SubtitleTrack {
                    source: Sub::External(Input::read(path.clone()).unwrap()),
                    offset_ms: 0,
                    mode: if i == 0 {
                        SubtitleMode::Soft
                    } else {
                        SubtitleMode::Burn
                    },
                })
                .collect();
            let result = publish(&req, &Control::default(), output, |_| {
                fs::write(changed, b"changed longer").unwrap();
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(fs::read(changed).unwrap(), b"changed longer");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 5);
            assert!(!req.destination.exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exchanged_stage_is_not_published_or_deleted() {
        let (dir, req) = fixture();
        let moved = dir.join("moved");
        let mut replacement = PathBuf::new();
        let result = publish(&req, &Control::default(), output, |path| {
            replacement = path.to_owned();
            fs::rename(path, &moved)?;
            fs::write(path, b"stranger")?;
            Ok(())
        });
        assert!(result.is_err());
        assert!(!req.destination.exists());
        assert_eq!(fs::read(replacement).unwrap(), b"stranger");
        assert_eq!(fs::read(moved).unwrap(), b"result");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_partial_and_unverified_stages_are_removed() {
        let (dir, req) = fixture();
        let ctl = Control::default();
        assert!(publish(&req, &ctl, |_| Ok(()), |_| Ok(())).is_err());
        assert!(
            publish(
                &req,
                &ctl,
                |file| {
                    output(file)?;
                    Err(std::io::Error::from(ErrorKind::StorageFull).into())
                },
                |_| Ok(())
            )
            .is_err()
        );
        assert!(publish(&req, &ctl, output, |_| bail!("malformed")).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(fs::read(&req.source.path).unwrap(), b"source");
        fs::remove_dir_all(dir).unwrap();
    }
}
