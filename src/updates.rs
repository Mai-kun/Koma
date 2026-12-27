//! Windows-only checks. All network and file verification lives in the signed-metadata helper.
use super::{MainWindow, Options, profile::Profile};
use slint::{ComponentHandle, SharedString};
use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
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
fn helper(op: &str, preview: bool) -> std::io::Result<Command> {
    let mut c = Command::new(std::env::current_exe()?.with_file_name("KomaUpdate.exe"));
    c.creation_flags(0x08000000)
        .args([op, VERSION, if preview { "preview" } else { "stable" }]);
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
        "Repository private or release unavailable." => {
            "Выпуск недоступен на GitHub. Повторите проверку позже."
        }
        "Invalid update signature."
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
            if let Some(value) = line.strip_prefix("progress ") {
                let msg = format!("Загрузка {value}%");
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
    stop: Option<Arc<AtomicBool>>,
    job: Option<std::thread::JoinHandle<()>>,
}
pub struct Updates {
    state: Rc<RefCell<State>>,
    timer: Rc<slint::Timer>,
}
impl Updates {
    pub fn finish(self, ui: &MainWindow, ok: bool) {
        self.timer.stop();
        let mut s = self.state.borrow_mut();
        if let Some(stop) = s.stop.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(job) = s.job.take() {
            let _ = job.join();
        }
        if ok && s.approve && !s.ticket.is_empty() {
            let opt = ui.global::<Options>();
            if let Err(error) =
                helper("install", opt.get_update_channel() == 1).and_then(|mut cmd| {
                    cmd.arg(&s.version)
                        .args(&s.ticket)
                        .arg(std::process::id().to_string())
                        .spawn()
                })
            {
                tracing::warn!(%error, "update helper launch failed");
            }
        }
    }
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

pub fn install(ui: &MainWindow, profile: Rc<Profile>) -> Updates {
    let state = Rc::new(RefCell::new(State::default()));
    let timer = Rc::new(slint::Timer::default());
    let controller = Updates {
        state: state.clone(),
        timer: timer.clone(),
    };
    let weak = ui.as_weak();
    let opt = ui.global::<Options>();
    opt.set_windows(true);
    opt.set_current_version(VERSION.into());
    schedule(ui, &timer, &profile, false);
    let profile2 = profile.clone();
    opt.on_update_action(move |action: SharedString, value| {
        let Some(ui) = weak.upgrade() else { return };
        let o = ui.global::<Options>();
        let op = action.as_str();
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
        if op == "defaults" || op == "notes" {
            let link = if op == "defaults" {
                "ms-settings:defaultapps?registeredAppUser=org.koma.Koma".to_owned()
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
            "policy" | "channel" | "interval" => {
                profile.change(|p| match op {
                    "policy" => p.update_policy = value.clamp(0, 3) as u8,
                    "channel" => {
                        p.update_preview = value == 1;
                        p.last_update = 0;
                    }
                    _ => p.update_weekly = value == 1,
                });
                profile.project(&ui);
                if op == "policy" {
                    s.approve = false;
                    o.set_update_approved(false);
                    if !s.ticket.is_empty() {
                        o.set_update_status("Установка отложена".into());
                    }
                }
                if op == "channel" {
                    s.approve = false;
                    o.set_update_approved(false);
                    s.ticket.clear();
                    s.version.clear();
                    o.set_update_ready(false);
                    o.set_update_available(false);
                    o.set_update_status("".into());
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
            "check" | "download" => {}
            _ => return,
        }
        timer.stop();
        let download = op == "download";
        let Ok(mut cmd) = helper(op, profile.read().update_preview) else {
            return;
        };
        if download {
            cmd.arg(&s.version);
        }
        s.approve = false;
        o.set_update_approved(false);
        s.ticket.clear();
        if !download {
            o.set_update_available(false);
            s.version.clear();
        }
        o.set_update_ready(false);
        o.set_update_busy(true);
        o.set_update_status("Проверка…".into());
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
