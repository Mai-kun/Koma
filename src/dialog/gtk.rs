//! Ленивый GTK3-диалог открытия файлов (Linux).
//!
//! `libgtk-3.so.0` загружается dlopen'ом при первом диалоге (библиотека НЕ
//! в DT_NEEDED — см. модуль `crate::dialog`). Сигнатуры сверены с заголовками
//! системы (инвариант AGENT.md №5): gtkmain.h (`gtk_init_check`),
//! gtkfilechoosernative.h, gtknativedialog.h, gtkfilechooser.h
//! (`GTK_FILE_CHOOSER_ACTION_OPEN` = 0), gtkfilefilter.h, gtkdialog.h
//! (`GTK_RESPONSE_ACCEPT` = -3), gslist.h (layout GSList), gobject.h
//! (`g_object_unref`), gmem.h (`g_free`).
//!
//! Диалог — `GtkFileChooserNative` (портал flatpak/нативный диалог
//! дистрибутива), вызывается из UI-потока; `run` крутит вложенный GMainLoop,
//! как и бэкенд gtk3 в rfd. Запасной бэкенд: предпочтение отдаётся внешним
//! zenity/kdialog (см. `exec.rs`) — свой процесс закрывается чисто рядом с
//! циклом winit, а здесь после `run` поверхность обязана получить unmap:
//! `hide` + прокачка цикла GTK (`gtk_events_pending` / `gtk_main_iteration_do`),
//! иначе на Wayland окно диалога остаётся на экране.
//!
//! Ref-семантика (gtknativedialog.c gtk-3-24): `run` берёт/отдаёт свой ref,
//! `destroy` — только `g_object_run_dispose`, unref НЕТ — значит после run
//! порядок строго: hide → destroy → g_object_unref (наша ссылка из `new`).

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::OnceLock;

use libloading::Library;

/// `GSList` (gslist.h: `struct _GSList { gpointer data; GSList *next; }`).
#[repr(C)]
struct GSList {
    data: *mut c_void,
    next: *mut GSList,
}

/// Лениво загруженная libgtk-3: dlopen-хэндл + признак инициализации.
struct Gtk {
    lib: Library,
}

// SAFETY: `Library` — dlopen-хэндл; dlsym потокобезопасен, а вызовы функций
// GTK модуль выполняет только из UI-потока (хендлеры Slint).
unsafe impl Send for Gtk {}
unsafe impl Sync for Gtk {}

/// Единая инициализация: dlopen + `gtk_init_check`. Ошибка кешируется —
/// повторные вызовы не пытаются снова (как `FfmpegRuntime`).
static GTK: OnceLock<Result<Gtk, String>> = OnceLock::new();

impl Gtk {
    fn get() -> anyhow::Result<&'static Gtk> {
        GTK.get_or_init(|| {
            let t0 = std::time::Instant::now();
            // SAFETY: dlopen стандартной системной библиотеки (libloading
            // по умолчанию RTLD_LAZY | RTLD_LOCAL).
            let lib = unsafe { Library::new("libgtk-3.so.0") }
                .map_err(|e| format!("libgtk-3.so.0 не загружается: {e}"))?;
            crate::prof::mark_once("dialog: libgtk-3.so.0 загружена (dlopen, лениво)");
            // SAFETY: gtk_init_check(int *argc, char ***argv) — gtkmain.h;
            // NULL-аргументы допустимы (разбор argv не нужен).
            unsafe {
                let init = lib
                    .get::<unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> c_int>(
                        b"gtk_init_check\0",
                    )
                    .map_err(|e| format!("gtk_init_check: {e}"))?;
                if init(core::ptr::null_mut(), core::ptr::null_mut()) == 0 {
                    return Err("gtk_init_check: GTK не инициализирован (нет дисплея?)".into());
                }
            }
            tracing::info!(
                target: "app",
                elapsed_ms = t0.elapsed().as_millis() as u64,
                "GTK3 загружен лениво (первый диалог)"
            );
            Ok(Gtk { lib })
        })
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Символ C-функции (имя — NUL-терминированный байтовый литерал).
    unsafe fn sym<T>(&self, name: &[u8]) -> anyhow::Result<libloading::Symbol<'_, T>> {
        // SAFETY: name валиден, lib — загруженный dlopen-хэндл.
        Ok(unsafe { self.lib.get::<T>(name) }?)
    }

    /// Открыть диалог GtkFileChooserNative. Все C-строки готовятся ДО создания
    /// диалога: после `new` путь единый, без `?` — `destroy` вызывается всегда.
    /// `save` — режим сохранения (ACTION_SAVE = 1, подтверждение перезаписи,
    /// предзаполненное имя `default_name`).
    ///
    /// SAFETY: GTK инициализирован; вызов из UI-потока; сигнатуры — из
    /// заголовков (см. доку модуля).
    unsafe fn run_dialog(
        &self,
        title: &str,
        filters: &[(&str, &[&str])],
        multiple: bool,
        save: bool,
        dir: bool,
        default_name: &str,
    ) -> anyhow::Result<Vec<PathBuf>> {
        // gtkfilechooser.h: ACTION_OPEN = 0, ACTION_SAVE = 1,
        // ACTION_SELECT_FOLDER = 2.
        const ACTION_OPEN: c_int = 0;
        const ACTION_SAVE: c_int = 1;
        const ACTION_SELECT_FOLDER: c_int = 2;
        const RESPONSE_ACCEPT: c_int = -3; // GTK_RESPONSE_ACCEPT

        let title_c = CString::new(title)?;
        let default_name_c = CString::new(default_name)?;
        // (имя фильтра, шаблоны); голые расширения разворачиваем в "*.ext" —
        // gtk_file_filter_add_pattern принимает ТОЛЬКО wildcard-шаблоны, и
        // каждый — отдельным вызовом. CString::new может упасть только на
        // внутреннем NUL в наших литералах — деградируем в пустую строку.
        let filters_c: Vec<(CString, Vec<CString>)> = filters
            .iter()
            .map(|(name, pats)| {
                (
                    CString::new(*name).unwrap_or_default(),
                    pats.iter()
                        .map(|p| crate::dialog::glob_pattern(p))
                        .filter_map(|p| CString::new(p).ok())
                        .collect(),
                )
            })
            .collect();

        // SAFETY: сигнатуры сверены с заголовками GTK3 (см. доку модуля).
        unsafe {
            let new = self.sym::<unsafe extern "C" fn(
                *const c_char,
                *mut c_void, // GtkWindow *parent
                c_int,
                *const c_char,
                *const c_char,
            ) -> *mut c_void>(b"gtk_file_chooser_native_new\0")?;
            let set_modal = self.sym::<unsafe extern "C" fn(*mut c_void, c_int)>(
                b"gtk_native_dialog_set_modal\0",
            )?;
            let set_multiple = self.sym::<unsafe extern "C" fn(*mut c_void, c_int)>(
                b"gtk_file_chooser_set_select_multiple\0",
            )?;
            let set_current_name = self.sym::<unsafe extern "C" fn(*mut c_void, *const c_char)>(
                b"gtk_file_chooser_set_current_name\0",
            )?;
            let set_overwrite_confirm = self.sym::<unsafe extern "C" fn(*mut c_void, c_int)>(
                b"gtk_file_chooser_set_do_overwrite_confirmation\0",
            )?;
            let run =
                self.sym::<unsafe extern "C" fn(*mut c_void) -> c_int>(b"gtk_native_dialog_run\0")?;
            let hide =
                self.sym::<unsafe extern "C" fn(*mut c_void)>(b"gtk_native_dialog_hide\0")?;
            let destroy =
                self.sym::<unsafe extern "C" fn(*mut c_void)>(b"gtk_native_dialog_destroy\0")?;
            let events_pending =
                self.sym::<unsafe extern "C" fn() -> c_int>(b"gtk_events_pending\0")?;
            let iteration_do =
                self.sym::<unsafe extern "C" fn(c_int) -> c_int>(b"gtk_main_iteration_do\0")?;
            let get_filename = self.sym::<unsafe extern "C" fn(*mut c_void) -> *mut c_char>(
                b"gtk_file_chooser_get_filename\0",
            )?;
            let get_filenames = self.sym::<unsafe extern "C" fn(*mut c_void) -> *mut GSList>(
                b"gtk_file_chooser_get_filenames\0",
            )?;
            let add_filter = self.sym::<unsafe extern "C" fn(*mut c_void, *mut c_void)>(
                b"gtk_file_chooser_add_filter\0",
            )?;
            let filter_new =
                self.sym::<unsafe extern "C" fn() -> *mut c_void>(b"gtk_file_filter_new\0")?;
            let filter_set_name = self.sym::<unsafe extern "C" fn(*mut c_void, *const c_char)>(
                b"gtk_file_filter_set_name\0",
            )?;
            let filter_add_pattern = self.sym::<unsafe extern "C" fn(*mut c_void, *const c_char)>(
                b"gtk_file_filter_add_pattern\0",
            )?;
            let unref = self.sym::<unsafe extern "C" fn(*mut c_void)>(b"g_object_unref\0")?;
            let g_free = self.sym::<unsafe extern "C" fn(*mut c_void)>(b"g_free\0")?;
            let slist_free = self.sym::<unsafe extern "C" fn(*mut GSList)>(b"g_slist_free\0")?;

            let native = new(
                title_c.as_ptr(),
                core::ptr::null_mut(), // без родителя (как rfd)
                if dir {
                    ACTION_SELECT_FOLDER
                } else if save {
                    ACTION_SAVE
                } else {
                    ACTION_OPEN
                },
                core::ptr::null(), // accept_label — по умолчанию
                core::ptr::null(), // cancel_label — по умолчанию
            );
            anyhow::ensure!(!native.is_null(), "gtk_file_chooser_native_new вернул NULL");

            set_modal(native, 1);
            if save {
                // Предзаполненное имя файла и запрос при перезаписи.
                set_current_name(native, default_name_c.as_ptr());
                set_overwrite_confirm(native, 1);
            } else if multiple && !dir {
                set_multiple(native, 1);
            }
            for (name, pats) in &filters_c {
                let filter = filter_new();
                if !filter.is_null() {
                    filter_set_name(filter, name.as_ptr());
                    // КАЖДЫЙ шаблон — отдельный вызов gtk_file_filter_add_pattern:
                    // список через ';'/пробел в одной строке = файлы невидимы.
                    // Голое расширение уже развёрнуто в "*.ext" (glob_pattern).
                    for p in pats {
                        filter_add_pattern(filter, p.as_ptr());
                    }
                    // Выборщик забирает свою ссылку; наша — unref (gobject.h).
                    add_filter(native, filter);
                    unref(filter);
                }
            }
            // «Все файлы» — обязательный выход из ограничивающих фильтров.
            let all = filter_new();
            if !all.is_null() {
                let all_name = CString::new("Все файлы").unwrap_or_default();
                let all_pat = CString::new("*").unwrap_or_default();
                filter_set_name(all, all_name.as_ptr());
                filter_add_pattern(all, all_pat.as_ptr());
                add_filter(native, all);
                unref(all);
            }

            let response = run(native);
            let mut out = Vec::new();
            if response == RESPONSE_ACCEPT {
                if multiple {
                    // GSList из gchar*: g_free каждой строки + g_slist_free
                    // (gslist.h: data — первый элемент).
                    let list = get_filenames(native);
                    let mut node = list;
                    while !node.is_null() {
                        let s = (*node).data as *mut c_char;
                        if !s.is_null() {
                            if let Ok(name) = CStr::from_ptr(s).to_str() {
                                out.push(PathBuf::from(name));
                            }
                            g_free(s as *mut c_void);
                        }
                        node = (*node).next;
                    }
                    slist_free(list);
                } else {
                    let s = get_filename(native);
                    if !s.is_null() {
                        if let Ok(name) = CStr::from_ptr(s).to_str() {
                            out.push(PathBuf::from(name));
                        }
                        g_free(s as *mut c_void);
                    }
                }
            }
            // Wayland: в приложении крутится winit, а не gtk_main() — окно
            // диалога закрывается только если явно hide'нуть поверхность и
            // прокачать цикл GTK (unmap/destroy уходят в композитор).
            hide(native);
            destroy(native);
            unref(native);
            while events_pending() != 0 {
                // Неблокирующая итерация (blocking = FALSE).
                let _ = iteration_do(0);
            }
            Ok(out)
        }
    }
}

/// Общая реализация (используется фасадом `mod.rs`).
pub(crate) fn pick_impl(title: &str, filters: &[(&str, &[&str])], multiple: bool) -> Vec<PathBuf> {
    run_impl(title, filters, multiple, false, false, "")
}

/// Диалог сохранения (используется фасадом `mod.rs`).
pub(crate) fn save_impl(
    title: &str,
    filters: &[(&str, &[&str])],
    default_name: &str,
) -> Vec<PathBuf> {
    run_impl(title, filters, false, true, false, default_name)
}

/// Диалог выбора папки (используется фасадом `mod.rs`).
pub(crate) fn dir_impl(title: &str) -> Vec<PathBuf> {
    run_impl(title, &[], false, false, true, "")
}

fn run_impl(
    title: &str,
    filters: &[(&str, &[&str])],
    multiple: bool,
    save: bool,
    dir: bool,
    default_name: &str,
) -> Vec<PathBuf> {
    let gtk = match Gtk::get() {
        Ok(g) => g,
        Err(err) => {
            tracing::warn!(target: "app", error = %err, "Установите zenity, kdialog или GTK 3 для выбора файлов");
            return Vec::new();
        }
    };
    // SAFETY: GTK инициализирован (gtk_init_check в Gtk::get), UI-поток.
    unsafe { gtk.run_dialog(title, filters, multiple, save, dir, default_name) }.unwrap_or_else(
        |err| {
            tracing::warn!(target: "app", error = %err, "диалог файлов не выполнен");
            Vec::new()
        },
    )
}
