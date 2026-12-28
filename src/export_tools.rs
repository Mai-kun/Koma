//! Worker-only lookup. Public Windows releases use only the packaged pair.
use std::io;
use std::path::{Path, PathBuf};

pub(crate) fn locate(pair: bool) -> io::Result<PathBuf> {
    let owned = std::env::current_exe()?.with_file_name("tools");
    if cfg!(all(
        windows,
        feature = "windows-system-codecs",
        not(debug_assertions)
    )) {
        let expected = owned
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .canonicalize()?
            .join("tools");
        if owned.canonicalize().ok().as_ref() != Some(&expected) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Восстановите папку tools из установщика Koma",
            ));
        }
        return find(vec![owned], &std::env::current_dir()?.canonicalize()?, true).map_err(|_| {
            io::Error::new(io::ErrorKind::NotFound, "Переустановите Koma для экспорта")
        });
    }
    let explicit = std::env::var_os("KOMA_TOOLS_DIR").map(PathBuf::from);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = match explicit {
        Some(dir) => vec![dir],
        None => std::iter::once(owned)
            .chain(std::env::split_paths(&path))
            .collect(),
    };
    find(dirs, &std::env::current_dir()?.canonicalize()?, pair)
}

fn find(dirs: Vec<PathBuf>, cwd: &Path, pair: bool) -> io::Result<PathBuf> {
    for dir in dirs {
        if !dir.is_absolute() {
            continue;
        }
        let Ok(base) = dir.canonicalize() else {
            continue;
        };
        if base == cwd {
            continue;
        }
        let usable = |name| {
            let path = binary(&dir, name);
            path.is_file() && path.canonicalize().is_ok_and(|p| p.parent() == Some(&base))
        };
        if usable("ffmpeg") && (!pair || usable("ffprobe")) {
            return Ok(dir);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        if pair {
            "Нужны ffmpeg и ffprobe в одной папке. Проверьте KOMA_TOOLS_DIR или PATH"
        } else {
            "Не найден ffmpeg. Проверьте KOMA_TOOLS_DIR или PATH"
        },
    ))
}

pub(crate) fn binary(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

#[test]
fn ignores_cwd_and_relative_entries_and_never_mixes_directories() {
    use std::fs;
    let root = crate::files::test_dir().canonicalize().unwrap();
    let a = root.join("tools one");
    let b = root.join("второй");
    for d in [&a, &b] {
        fs::create_dir(d).unwrap();
    }
    fs::write(binary(&a, "ffmpeg"), []).unwrap();
    fs::write(binary(&b, "ffprobe"), []).unwrap();
    let dirs = || vec![PathBuf::from("."), a.clone(), b.clone()];
    assert!(find(dirs(), &root, true).is_err());
    assert!(find(dirs(), &a, false).is_err());
    assert_eq!(find(dirs(), &root, false).unwrap(), a);
    fs::write(binary(&b, "ffmpeg"), []).unwrap();
    assert_eq!(find(dirs(), &root, true).unwrap(), b);
    fs::remove_dir_all(root).unwrap();
}
