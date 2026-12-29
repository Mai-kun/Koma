//! Небольшие утилиты путей и окружения (кроссплатформенные, без зависимостей).

use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
pub(crate) mod defaults;

/// Non-interactive helpers must never allocate a console beside the GUI.
/// Leave redirection, cancellation and ownership of the child to each caller.
pub(crate) fn background_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new(program);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    Command::new(program)
}

/// Есть ли исполняемый файл с именем `bin` в PATH.
pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
}

/// Percent-decoding (`%XX`) для путей из URI; `+` НЕ превращаем в пробел
/// (это пути, не query-формы). Битые `%`-последовательности остаются как есть.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(pair) = s.get(i + 1..i + 3)
            && pair.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(b) = u8::from_str_radix(pair, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok().filter(|s| !s.contains('\0'))
}

fn is_drive_path(path: &str) -> bool {
    cfg!(windows)
        && matches!(path.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

/// Строка вывода диалога/буфера обмена → локальный путь: `file://`-URL
/// (с percent-encoding и пустым/`localhost`-хостом) или обычный путь.
/// Пустые строки, комментарии uri-list (`#…`) и прочие URI-схемы — `None`.
pub fn uri_or_plain_path(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() || line.contains('\0') || line.starts_with('#') {
        return None;
    }
    if let Some(rest) = line.strip_prefix("file://") {
        let rest = rest
            .strip_prefix("localhost")
            .filter(|s| s.starts_with('/'))
            .unwrap_or(rest);
        // Decode the path only, never turn an encoded authority into a local path.
        if !rest.starts_with('/') && !is_drive_path(rest) {
            return None;
        }
        let decoded = percent_decode(rest)?;
        #[cfg(windows)]
        if let Some(path) = decoded.strip_prefix('/')
            && is_drive_path(path)
        {
            return Some(path.to_owned());
        }
        (decoded.starts_with('/') || is_drive_path(&decoded)).then_some(decoded)
    } else if line.starts_with('/') || is_drive_path(line) {
        Some(line.to_string())
    } else {
        None
    }
}

/// Первый существующий файл из набора строк (`uri-list`/plain paths).
pub fn first_existing_file(text: &str) -> Option<PathBuf> {
    text.lines()
        .filter_map(uri_or_plain_path)
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn background_child_keeps_pipes_without_a_console() {
        const CHILD: &str = "KOMA_TEST_BACKGROUND_CHILD";
        if std::env::var_os(CHILD).is_some() {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetConsoleWindow() -> *mut std::ffi::c_void;
            }
            // SAFETY: this parameterless query returns a borrowed HWND or null.
            assert!(unsafe { GetConsoleWindow() }.is_null());
            println!("helper-output");
            eprintln!("helper-diagnostic");
            return;
        }

        let out = background_command(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "paths::tests::background_child_keeps_pipes_without_a_console",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("helper-output"));
        assert!(String::from_utf8_lossy(&out.stderr).contains("helper-diagnostic"));
    }

    #[test]
    fn percent_decode_utf8_and_spaces() {
        assert_eq!(
            percent_decode("/home/u/pic%20name.png").unwrap(),
            "/home/u/pic name.png"
        );
        assert_eq!(
            percent_decode("/%D0%9C%D1%83%D0%B7%D1%8B%D0%BA%D0%B0/a.flac").unwrap(),
            "/Музыка/a.flac"
        );
        // '+' — литерал для путей.
        assert_eq!(percent_decode("/tmp/a+b.png").unwrap(), "/tmp/a+b.png");
        // Битая последовательность — как есть.
        assert_eq!(percent_decode("/tmp/1%ZZ.png").unwrap(), "/tmp/1%ZZ.png");
    }

    #[test]
    fn invalid_paths_never_alias_valid_local_names() {
        for input in [
            "file:///tmp/%ff.png",
            "file:///tmp/%C3.png",
            "file:///tmp/%00.png",
            "file://%2Ftmp%2Fx.png",
            "file://localhost%2Ftmp/x",
            "/tmp/bad\0file",
        ] {
            assert_eq!(uri_or_plain_path(input), None, "{input}");
        }
        assert_eq!(
            uri_or_plain_path("file:///tmp/%EF%BF%BD.png").as_deref(),
            Some("/tmp/�.png")
        );
        assert_eq!(
            uri_or_plain_path("/tmp/%FF.png").as_deref(),
            Some("/tmp/%FF.png")
        );
    }

    #[test]
    fn uri_or_plain_path_variants() {
        assert_eq!(
            uri_or_plain_path("file:///home/u/a%2Bb.png").as_deref(),
            Some("/home/u/a+b.png")
        );
        assert_eq!(
            uri_or_plain_path("file://localhost/tmp/x.flac").as_deref(),
            Some("/tmp/x.flac")
        );
        assert_eq!(
            uri_or_plain_path("/tmp/plain.flac\r").as_deref(),
            Some("/tmp/plain.flac")
        );
        assert_eq!(uri_or_plain_path("https://example.com/x"), None);
        assert_eq!(uri_or_plain_path("file://remote/tmp/x"), None);
        assert_eq!(percent_decode("/%a中").unwrap(), "/%a中");
        #[cfg(windows)]
        {
            assert_eq!(
                uri_or_plain_path(r"C:\music\a.flac").as_deref(),
                Some(r"C:\music\a.flac")
            );
            assert_eq!(
                uri_or_plain_path("file:///C:/test%201.png").as_deref(),
                Some("C:/test 1.png")
            );
            assert_eq!(uri_or_plain_path("C:relative.png"), None);
        }
        assert_eq!(uri_or_plain_path("   "), None);
        // Комментарии запрещены спецификацией uri-list.
        assert_eq!(uri_or_plain_path("# comment line"), None);
    }

    /// Ровно то, что кладёт в буфер Dolphin при копировании файла:
    /// text/uri-list с CRLF и URL-кодированием пробелов (%20).
    #[test]
    fn dolphin_style_uri_list() {
        let dir = std::env::temp_dir();
        let name = "koma dolphin %test.png"; // пробелы Dolphin кодирует %20
        let path = dir.join(name);
        std::fs::write(&path, b"x").expect("tmp файл создаётся");
        let encoded = path.display().to_string().replace('%', "%25");
        let encoded = encoded.replace(' ', "%20");
        let uri_list = format!("file://{encoded}\r\n");
        let got = first_existing_file(&uri_list).expect("файл из uri-list найден");
        assert_eq!(got, path);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn first_existing_file_picks_first_real() {
        let dir = std::env::temp_dir();
        let path = dir.join("koma-paths-test-marker.png");
        std::fs::write(&path, b"x").expect("tmp файл создаётся");
        let text = format!("file:///nonexistent/nope.png\n{}\r\n", path.display());
        let got = first_existing_file(&text).expect("файл найден");
        assert_eq!(got, path);
        std::fs::remove_file(&path).ok();
    }
}
