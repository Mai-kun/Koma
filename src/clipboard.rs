//! Чтение пути медиафайла из буфера обмена (Ctrl+V).
//!
//! Резервный путь открытия наравне с drag-and-drop: нативный Wayland DnD
//! реализован локальным патчем winit (`patches/winit`, wl_data_device_manager
//! — см. `src/platform_impl/linux/wayland/dnd.rs` патча); X11/XWayland и
//! Windows используют апстримный `DroppedFile`. Ctrl+V работает на всех
//! платформах и не требует патченного пути (wl-paste/xclip).
//!
//! Без тяжёлых зависимостей: `wl-paste` (Wayland, предпочитается), затем
//! `xclip` (X11/XWayland). Поддерживаются `text/uri-list` (`file://…` с
//! percent-encoding) и обычные пути — разбор в [`crate::paths`].

use std::path::PathBuf;
use std::process::Command;

/// Первый существующий медиапуть из буфера обмена (или `None`).
pub fn paste_path() -> Option<PathBuf> {
    let text = read_text()?;
    crate::paths::first_existing_file(&text)
}

/// Положить текст в буфер обмена (панель «ⓘ»: «Копировать характеристики»).
/// Wayland — `wl-copy`, X11/XWayland — `xclip -selection clipboard`;
/// возвращает `true`, если хотя бы один инструмент сработал.
pub fn copy_text(text: &str) -> bool {
    let mut sent = false;
    if crate::paths::which("wl-copy") {
        sent = spawn_copy(&["wl-copy"], text) || sent;
    }
    if !sent && crate::paths::which("xclip") {
        // xclip: данные подаются через stdin, процесс сам уходит в фон
        // (демонизируется) и держит содержимое до вставки.
        sent = spawn_copy(&["xclip", "-selection", "clipboard"], text);
    }
    if sent {
        tracing::info!(target: "app", bytes = text.len(), "текст скопирован в буфер обмена");
    }
    sent
}

/// Запустить инструмент копирования, записать текст в stdin; процесс
/// дожидается в фоновом потоке (wl-copy/xclip уходит в фон сами — wait
/// не блокирует UI, а зомби не остаётся).
fn spawn_copy(args: &[&str], text: &str) -> bool {
    use std::io::Write;
    match Command::new(args[0])
        .args(&args[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            let ok = child
                .stdin
                .take()
                .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
            // stdin закрыт (drop) — инструмент получил EOF; переапим в фоне.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            if !ok {
                tracing::warn!(target: "app", tool = args[0], "запись в stdin не удалась");
            }
            ok
        }
        Err(err) => {
            tracing::warn!(target: "app", tool = args[0], error = %err, "инструмент копирования не запущен");
            false
        }
    }
}

/// Текст буфера обмена: uri-list / plain text через wl-paste или xclip.
fn read_text() -> Option<String> {
    if crate::paths::which("wl-paste") {
        // Wayland: сначала mime text/uri-list (файловые менеджеры), затем
        // общий текст (обычный путь из терминала).
        for mime in ["text/uri-list", "text/plain;charset=utf-8", "text/plain"] {
            if let Ok(out) = Command::new("wl-paste").arg("--type").arg(mime).output()
                && out.status.success()
            {
                let s = String::from_utf8_lossy(&out.stdout).into_owned();
                if !s.trim().is_empty() {
                    return Some(s);
                }
            }
        }
    }
    if crate::paths::which("xclip") {
        for args in [
            &["-selection", "clipboard", "-o", "-t", "text/uri-list"][..],
            &["-selection", "clipboard", "-o"][..],
        ] {
            if let Ok(out) = Command::new("xclip").args(args).output()
                && out.status.success()
            {
                let s = String::from_utf8_lossy(&out.stdout).into_owned();
                if !s.trim().is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::paste_path;

    #[test]
    fn paste_path_empty_clipboard_is_none() {
        // Тест не задаёт буфер обмена: если wl-paste/xclip вернут пустоту —
        // None; реальный файл в буфере — Some. Детерминированно проверяем
        // только отсутствие паники и корректный тип.
        let _ = paste_path();
    }

    /// Живой тест копирования текста (панель «ⓘ»): wl-copy/wl-paste.
    /// Запуск: `cargo test -- --ignored` (нужна Wayland-сессия и wl-clipboard).
    #[test]
    #[ignore]
    fn copy_text_roundtrip() {
        use std::process::Command;
        let text = "koma: проверка копирования характеристик";
        assert!(super::copy_text(text));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let out = Command::new("wl-paste")
            .output()
            .expect("wl-paste доступен");
        // wl-copy завершает строку переводом строки — сравниваем по trim.
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), text);
    }

    /// Живой тест в стиле Dolphin: копируем «файл» через wl-copy с MIME
    /// text/uri-list и CRLF-переводами (ровно так Dolphin кладёт файл в
    /// буфер), затем paste_path должен открыть этот файл.
    /// Запуск: `cargo test -- --ignored` (нужны Wayland-сессия и wl-clipboard).
    /// wl-copy остаётся резидентным источником данных — stdio в null и kill
    /// в конце (иначе он держит чужие pipe'ы).
    #[test]
    #[ignore]
    fn paste_path_reads_real_clipboard() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if self.0.kill().is_ok() {
                    let _ = self.0.wait();
                }
            }
        }
        let dir = std::env::temp_dir();
        let path = dir.join("koma clipboard live test.png");
        std::fs::write(&path, b"x").expect("tmp файл создаётся");
        // Dolphin: file://-URL с URL-кодированием пробелов и \r\n в конце.
        let encoded = path.display().to_string().replace(' ', "%20");
        let uri_list = format!("file://{encoded}\r\n");
        let mut copy = KillOnDrop(
            Command::new("wl-copy")
                .arg("-t")
                .arg("text/uri-list")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("wl-copy доступен"),
        );
        copy.0
            .stdin
            .take()
            .expect("stdin wl-copy")
            .write_all(uri_list.as_bytes())
            .ok();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let got = paste_path().expect("путь из буфера прочитан");
        drop(copy);
        assert_eq!(got, path);
        std::fs::remove_file(&path).ok();
    }
}
