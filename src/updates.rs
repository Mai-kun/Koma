//! Windows-only checks. All network and file verification lives in the signed-metadata helper.
use super::{LeaveImage, MainWindow, Options, profile::Profile};
use slint::{ComponentHandle, SharedString};
use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VERSION: &str = env!("CARGO_PKG_VERSION");
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn helper(op: &str, profile: &Profile) -> std::io::Result<Command> {
    let channel = profile.read().update_channel(env!("CARGO_PKG_VERSION_PRE"));
    let exe = std::env::current_exe()?.with_file_name("KomaUpdate.exe");
    let mut c = crate::paths::background_command(exe);
    c.args([op, VERSION, channel]);
    Ok(c)
}
fn show_guide(ui: &MainWindow, name: &str) {
    // Open only known files from the package with the system text viewer.
    let result = std::env::current_exe().and_then(|exe| {
        let path = exe.with_file_name(name);
        let root = std::env::var_os("SystemRoot").ok_or(std::io::ErrorKind::NotFound)?;
        Command::new(std::path::PathBuf::from(root).join("System32/notepad.exe"))
            .arg(path)
            .spawn()
    });
    if result.is_err() {
        ui.global::<Options>()
            .set_notice(format!("Откройте {name} в папке Koma").into());
    }
}

fn update_error(message: &str) -> &'static str {
    match message {
        "Close other Koma windows first." | "Could not verify running Koma instances." => {
            "Закройте остальные окна Koma и повторите попытку."
        }
        "Install Koma first." => "Для перезапуска нужна установленная версия Koma.",
        "Repository private or release unavailable." => {
            "Выпуск недоступен на GitHub. Повторите проверку позже."
        }
        "Invalid update signature."
        | "Incomplete installer."
        | "Installer hash mismatch."
        | "Invalid installer hash or length." => {
            "Подлинность обновления не подтверждена. Установка заблокирована."
        }
        "Update signing identity unavailable." => "В этой сборке нет ключа проверки обновлений.",
        "Отменено" => "Загрузка или проверка отменена.",
        "Unsupported Windows build." => {
            "Для этого обновления требуется более новая версия Windows."
        }
        _ => {
            "Не удалось проверить или загрузить обновление. Проверьте соединение и повторите попытку."
        }
    }
}

fn run(
    mut cmd: Command,
    stop: Arc<AtomicBool>,
    ui: slint::Weak<MainWindow>,
) -> Result<String, String> {
    let mut p = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let out = p.stdout.take().ok_or("Нет канала обновления")?;
    let reader = std::thread::spawn(move || {
        let mut result = String::new();
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if line == "verifying" || line.starts_with("progress ") {
                let msg = match line.strip_prefix("progress ") {
                    Some(value) => format!("Загрузка {value}%"),
                    None => "Проверка установщика…".to_owned(),
                };
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    ui.global::<Options>().set_update_status(msg.into())
                });
            } else {
                result = line;
            }
        }
        result
    });
    let start = std::time::Instant::now();
    loop {
        if p.try_wait().is_ok_and(|s| s.is_some()) {
            break;
        }
        if stop.load(Ordering::Acquire) || start.elapsed() > Duration::from_secs(420) {
            let _ = p.kill();
            let _ = p.wait();
            let _ = reader.join();
            return Err("Отмена или истекло время ожидания".into());
        }
        std::thread::park_timeout(Duration::from_millis(150));
    }
    let result = reader.join().map_err(|_| "Ошибка чтения")?;
    if let Some(e) = result.strip_prefix("error ") {
        return Err(e.to_owned());
    }
    if !p.wait().is_ok_and(|s| s.success()) {
        return Err("Проверка завершилась ошибкой".into());
    }
    Ok(result)
}

#[derive(Default)]
struct State {
    version: String,
    ticket: Vec<String>,
    approve: bool,
    restart: bool,
    verifying_restart: bool,
    stop: Option<Arc<AtomicBool>>,
    job: Option<std::thread::JoinHandle<()>>,
}
pub struct Updates {
    state: Rc<RefCell<State>>,
    timer: Rc<slint::Timer>,
}
impl Updates {
    pub fn finish(self, profile: &Profile, ok: bool) {
        self.timer.stop();
        let mut s = self.state.borrow_mut();
        if let Some(stop) = s.stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(job) = s.job.take() {
            let _ = job.join();
        }
        if !ok || !(s.approve || s.restart) || s.ticket.is_empty() {
            if s.restart {
                restart_failed(
                    "Не удалось подтвердить сохранение настроек. Установка отменена. Откройте Koma и проверьте настройки.",
                );
            }
            return;
        }
        let action = if s.restart { "restart" } else { "install" };
        if let Err(error) = helper(action, profile).and_then(|mut cmd| {
            cmd.arg(&s.version)
                .args(&s.ticket)
                .arg(std::process::id().to_string())
                .spawn()
        }) {
            tracing::warn!(%error, "update helper launch failed");
            if s.restart {
                restart_failed(
                    "Не удалось запустить обновление. Откройте Koma и повторите попытку.",
                );
            }
        }
    }
}

// The main event loop has already stopped. Ordinary exit remains silent.
fn restart_failed(message: &str) {
    rfd::MessageDialog::new()
        .set_title("Обновление Koma")
        .set_description(message)
        .set_level(rfd::MessageLevel::Error)
        .show();
}

fn schedule(ui: &MainWindow, timer: &slint::Timer, profile: &Profile, failed: bool) {
    timer.stop();
    let p = profile.read();
    if p.update_policy == 0 {
        return;
    }
    let interval: u64 = if p.update_weekly { 604800 } else { 86400 };
    let delay = if failed {
        3600
    } else {
        interval
            .saturating_sub(now().saturating_sub(p.last_update))
            .max(30)
    };
    let weak = ui.as_weak();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(delay),
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Options>()
                    .invoke_update_action("check".into(), 0);
            }
        },
    );
}

pub fn install(
    ui: &MainWindow,
    profile: Rc<Profile>,
    guard: Rc<dyn Fn(LeaveImage) -> bool>,
) -> Updates {
    let state = Rc::new(RefCell::new(State::default()));
    let timer = Rc::new(slint::Timer::default());
    let controller = Updates {
        state: state.clone(),
        timer: timer.clone(),
    };
    let weak = ui.as_weak();
    let opt = ui.global::<Options>();
    let closing = state.clone();
    let close = profile.clone();
    let window = ui.as_weak();
    opt.on_restart_verified(move || {
        let Some(ui) = window.upgrade() else { return };
        let o = ui.global::<Options>();
        if !o.get_update_ready() || o.get_update_busy() || closing.borrow().ticket.is_empty() {
            return;
        }
        // Never arm a later, unrelated exit on a veto. Only an explicit
        // discard retries this same close through the unsaved-changes dialog.
        if o.get_associations_busy() || !guard(LeaveImage::Restart) {
            o.set_update_status(
                "Завершите операции и повторите перезапуск, когда будете готовы.".into(),
            );
            return;
        }
        o.set_update_status("Установка и перезапуск…".into());
        close.capture();
        closing.borrow_mut().restart = slint::quit_event_loop().is_ok();
    });
    schedule(ui, &timer, &profile, false);
    let profile2 = profile.clone();
    opt.on_update_action(move |action: SharedString, value| {
        let Some(ui) = weak.upgrade() else { return };
        let o = ui.global::<Options>();
        let op = action.as_str();
        if op == "defaults" {
            if let Err(error) = crate::paths::defaults::open() {
                tracing::warn!(%error, "Windows Default Apps activation failed");
                let message = format!(
                    "Откройте «Параметры Windows → Приложения → Приложения по умолчанию». {error}"
                );
                if o.get_associations_open() {
                    o.set_associations_status(message.into());
                } else {
                    o.set_notice(message.into());
                }
            }
            return;
        }
        if op == "help" || op == "notices" {
            show_guide(
                &ui,
                if op == "help" {
                    "README.txt"
                } else {
                    "THIRD-PARTY-NOTICES.txt"
                },
            );
            return;
        }
        let mut s = state.borrow_mut();
        if op == "reset" {
            timer.stop();
            s.verifying_restart = false;
            s.approve = false;
            o.set_update_approved(false);
            s.version.clear();
            s.ticket.clear();
            o.set_update_available(false);
            o.set_update_ready(false);
            o.set_update_status("".into());
            if let Some(stop) = &s.stop {
                stop.store(true, Ordering::Release);
            }
            return;
        }
        if op == "cancel" {
            if let Some(stop) = &s.stop {
                stop.store(true, Ordering::Release);
            }
            return;
        }
        if matches!(op, "notes" | "repo" | "releases") {
            let link = if op == "repo" {
                "https://github.com/Mai-kun/Koma".to_owned()
            } else if op == "releases" {
                "https://github.com/Mai-kun/Koma/releases".to_owned()
            } else {
                format!(
                    "https://github.com/Mai-kun/Koma/releases/tag/v{}",
                    s.version
                )
            };
            if let Some(root) = std::env::var_os("SystemRoot") {
                let _ = Command::new(std::path::PathBuf::from(root).join("explorer.exe"))
                    .arg(link)
                    .spawn();
            }
            return;
        }
        if o.get_update_busy() {
            return;
        }
        match op {
            "policy" | "interval" => {
                profile.change(|p| {
                    if op == "policy" {
                        p.update_policy = value.clamp(0, 3) as u8;
                    } else {
                        p.update_weekly = value == 1;
                    }
                });
                profile.project(&ui);
                if op == "policy" {
                    s.approve = false;
                    o.set_update_approved(false);
                    if !s.ticket.is_empty() {
                        o.set_update_status("Установка отложена".into());
                    }
                }
                if s.ticket.is_empty() {
                    schedule(&ui, &timer, &profile, false);
                }
                return;
            }
            "install" if !s.ticket.is_empty() => {
                s.approve = !s.approve;
                o.set_update_approved(s.approve);
                o.set_update_status(
                    if s.approve {
                        "Установка после обычного выхода. Нажмите ещё раз для отмены."
                    } else {
                        "Установка отложена"
                    }
                    .into(),
                );
                return;
            }
            "restart" if !s.ticket.is_empty() => {}
            "check" | "download" => {}
            _ => return,
        }
        timer.stop();
        let download = op == "download";
        let restart = op == "restart";
        let Ok(mut cmd) = helper(if restart { "verify" } else { op }, &profile) else {
            o.set_update_status("Не удалось запустить проверку.".into());
            return;
        };
        if download || restart {
            cmd.arg(&s.version);
        }
        s.verifying_restart = restart;
        if restart {
            cmd.args(&s.ticket).arg(std::process::id().to_string());
        } else {
            s.approve = false;
            o.set_update_approved(false);
            s.ticket.clear();
            if !download {
                o.set_update_available(false);
                s.version.clear();
            }
            o.set_update_ready(false);
        }
        o.set_update_busy(true);
        o.set_update_status(
            if restart {
                "Проверка перед безопасным выходом…"
            } else {
                "Проверка…"
            }
            .into(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        s.stop = Some(stop.clone());
        let weak = ui.as_weak();
        s.job = Some(std::thread::spawn(move || {
            let result = run(cmd, stop.clone(), weak.clone());
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let o = ui.global::<Options>();
                o.set_update_busy(false);
                let msg = if stop.load(Ordering::Acquire) {
                    "error Отменено".to_owned()
                } else {
                    result.unwrap_or_else(|e| format!("error {e}"))
                };
                o.invoke_update_result(msg.into());
            });
        }));
    });
    let weak = ui.as_weak();
    let timer = controller.timer.clone();
    let state = controller.state.clone();
    let profile = profile2;
    let settings = ui.global::<Options>();

    settings.on_update_result(move |result| {
        let Some(ui) = weak.upgrade() else { return };
        let o = ui.global::<Options>();
        let mut s = state.borrow_mut();
        s.stop = None;
        let msg = result.as_str();
        if std::mem::take(&mut s.verifying_restart) {
            if msg == "verified" {
                drop(s);
                o.invoke_restart_verified();
            } else {
                let reason = msg.trim_start_matches("error ");
                if !matches!(
                    reason,
                    "Отменено"
                        | "Close other Koma windows first."
                        | "Could not verify running Koma instances."
                ) {
                    s.ticket.clear();
                    s.approve = false;
                    o.set_update_approved(false);
                    o.set_update_ready(false);
                    schedule(&ui, &timer, &profile, true);
                }
                o.set_update_status(update_error(reason).into());
            }
            return;
        }
        let mut download = false;
        let status = if let Some(v) = msg.strip_prefix("available ") {
            s.version = v.into();
            o.set_update_available(true);
            download = profile.read().update_policy >= 2;
            format!("Доступна версия {v}")
        } else if msg == "current" {
            o.set_update_available(false);
            "Установлена последняя версия".into()
        } else if let Some(ticket) = msg.strip_prefix("ready ") {
            s.ticket = ticket.split_whitespace().map(str::to_owned).collect();
            s.approve = profile.read().update_policy == 3;
            o.set_update_approved(s.approve);
            o.set_update_ready(true);
            format!(
                "{} · {}",
                s.version,
                if s.approve {
                    "Установка при выходе"
                } else {
                    "Загрузка проверена"
                }
            )
        } else {
            update_error(msg.trim_start_matches("error ")).to_owned()
        };
        drop(s);
        o.set_update_status(status.into());
        let failed = msg.starts_with("error ");
        if !failed {
            profile.change(|p| p.last_update = now());
            profile.project(&ui);
        }
        if !o.get_update_ready() {
            schedule(&ui, &timer, &profile, failed);
        } else {
            timer.stop();
        }
        if download {
            o.invoke_update_action("download".into(), 0);
        }
    });
    controller
}
