//! Точка входа media-player (Этап 2: аудио, роутер медиа, HUD).
//!
//! Поднимает окно Slint (`background: transparent` — инвариант AGENT.md №1),
//! подключает underlay-рендер libplacebo через `set_rendering_notifier`
//! (RenderingState::BeforeRendering). Роутер классифицирует открытые файлы
//! (Image/Audio/Video) и строит смешанный плейлист по родительской папке;
//! аудио декодируется symphonia в выделенном потоке и выводится через cpal
//! (изображения и symphonia-аудио FFmpeg НЕ инициализируют — инвариант №2).
//!
//! Энергосбережение: постоянных таймеров нет — таймеры живут только пока
//! есть работа (декодирование, играющий трек); HUD скрывается одним
//! SingleShot-таймером через 2.5 с неактивности мыши, а таймлайн обновляется
//! только при видимом HUD и играющем треке.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod audio;
mod media;
mod player;
mod render;
mod router;

slint::include_modules!();

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use winit::window::{Cursor, CursorIcon};

/// Канал декодирования: рабочий поток -> UI-поток (изображения и обложки).
type DecodeResult = anyhow::Result<render::image_pass::DecodedImage>;

/// Позднее связывание замыканий запуска (open_path нужен до определения
/// audio_poll, а тот — до заполнения слота).
type LateFnSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Открыть файл через диалог (кнопка HUD / клавиша O).
fn pick_file() -> Option<PathBuf> {
    let path = rfd::FileDialog::new()
        .set_title("Открыть медиафайл")
        .add_filter(
            "Изображения",
            &["jpg", "jpeg", "png", "bmp", "webp", "qoi", "ppm", "pgm", "pbm", "pam", "tga", "hdr", "ff"],
        )
        .add_filter("Аудио", &["flac", "mp3", "ogg", "oga", "opus", "wav", "m4a", "aac", "aif", "aiff"])
        .add_filter("Видео", &["mp4", "mkv", "webm", "avi", "mov", "ts", "m4v", "ogv"]);
    let path = path.pick_file();
    if path.is_none() {
        tracing::info!(target: "app", "диалог открытия файла отменён");
    }
    path
}

/// Формат времени «M:SS» / «H:MM:SS» из микросекунд.
fn fmt_time(us: u64) -> String {
    let total = us / 1_000_000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Взвести SingleShot-таймер автоскрытия HUD (2.5 с без движения мыши).
/// Если курсор стоит над панелью управления — скрытие откладывается
/// (перевзводим таймер).
fn arm_hud_hide(timer: &Rc<slint::Timer>, weak: &slint::Weak<MainWindow>) {
    let cb_timer = Rc::clone(timer);
    let cb_weak = weak.clone();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(2500),
        move || {
            let Some(ui) = cb_weak.upgrade() else { return };
            if ui.get_hud_hover() {
                // Курсор на панели управления — отложить скрытие.
                arm_hud_hide(&cb_timer, &cb_weak);
            } else {
                ui.set_hud_visible(false);
                ui.window().request_redraw();
            }
        },
    );
}

fn main() -> anyhow::Result<()> {
    // Условный ноль времени старта: первая строка main().
    let start = Instant::now();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let ui = MainWindow::new()?;
    tracing::info!(
        elapsed_ms = start.elapsed().as_millis() as u64,
        "окно создано (включая компиляцию загруженного UI)"
    );

    let audio_device = audio::output::AudioOutput::default_device_name();
    tracing::info!(
        device = audio_device.as_deref().unwrap_or("<нет>"),
        "аудиовыход по умолчанию"
    );

    // ---- Рендер-пайплайн (libplacebo underlay) ----
    let renderer = Rc::new(RefCell::new(render::Renderer::new()));
    ui.window().set_rendering_notifier({
        let renderer = Rc::clone(&renderer);
        move |state, api| renderer.borrow_mut().notify(state, api)
    })?;

    // ---- Канал декодирования + опрос результатов ----
    // Таймер живёт только пока есть незавершённые декодирования: poll()
    // останавливает его, когда результаты забраны и задач больше нет.
    let (decode_tx, decode_rx) = crossbeam_channel::bounded::<DecodeResult>(4);
    let decode_pending = Rc::new(Cell::new(0usize));
    let poll_timer = Rc::new(slint::Timer::default());

    // Обработчик результата декодирования: общая логика для poll-цикла.
    let poll_ui = ui.as_weak();
    let poll_renderer = Rc::clone(&renderer);
    let poll_cursor = Rc::new(Cell::new(false));
    let poll = {
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        move || {
            let Some(ui) = poll_ui.upgrade() else { return };

            while let Ok(result) = decode_rx.try_recv() {
                pending.set(pending.get().saturating_sub(1));
                match result {
                    Ok(img) => {
                        ui.set_has_image(true);
                        // Обложка аудиотрека не перебивает заголовок файла.
                        if img.path != "cover-art" {
                            ui.set_file_title(img.path.clone().into());
                        }
                        ui.set_status_text(String::new().into());
                        poll_renderer.borrow_mut().image_pass_mut().set_decoded(img);
                        ui.window().request_redraw();
                    }
                    Err(err) => {
                        ui.set_status_text(format!("Ошибка: {err}").into());
                    }
                }
            }

            // Курсор grab/grabbing — только при загруженном изображении.
            let grab = poll_renderer.borrow().has_image();
            if grab != poll_cursor.get() {
                poll_cursor.set(grab);
                let cursor = if grab {
                    Cursor::Icon(CursorIcon::Grab)
                } else {
                    Cursor::Icon(CursorIcon::Default)
                };
                ui.window().with_winit_window(|w| w.set_cursor(cursor));
            }

            // Статика: задач нет и результаты забраны — таймер не нужен.
            if pending.get() == 0 && decode_rx.try_recv().is_err() {
                timer.stop();
            }
        }
    };
    let poll = Rc::new(poll);

    // Включение таймера опроса результатов (общий для изображений и обложек).
    let start_poll = {
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        let poll = Rc::clone(&poll);
        move || {
            pending.set(pending.get() + 1);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(60),
                {
                    let poll = Rc::clone(&poll);
                    move || poll()
                },
            );
        }
    };

    // Запуск декода в рабочем потоке (UI-поток не читает диск).
    let spawn_decode = {
        let tx = decode_tx.clone();
        let start_poll = start_poll.clone();
        Rc::new(move |path: PathBuf| {
            start_poll();
            let tx = tx.clone();
            std::thread::spawn(move || {
                tracing::info!(target: "app", path = %path.display(), "рабочий поток: декодирование изображения");
                let result = render::image_pass::decode_image_file(&path);
                if let Err(err) = &result {
                    tracing::error!(target: "app", path = %path.display(), error = %err, "декодирование не удалось");
                }
                // Отправляем даже при ошибке — UI покажет статус.
                let _ = tx.send(result);
            });
        })
    };

    // Декод обложки аудиотрека из памяти метаданных.
    let spawn_cover_decode = {
        let tx = decode_tx.clone();
        let start_poll = start_poll.clone();
        Rc::new(move |cover: Vec<u8>| {
            start_poll();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let result = render::image_pass::decode_image_bytes(&cover);
                if let Err(err) = &result {
                    tracing::warn!(target: "audio", error = %err, "декодирование обложки не удалось");
                }
                let _ = tx.send(result);
            });
        })
    };

    // ---- Плеер, плейлист, таймеры ----
    let player = Rc::new(RefCell::new(player::Player::new()));
    let playlist = Rc::new(RefCell::new(router::Playlist::default()));
    let audio_timer = Rc::new(slint::Timer::default());
    let hud_hide_timer = Rc::new(slint::Timer::default());
    // Таймер перерисовки видео: живёт только пока видео играет (энергия —
    // AGENT.md, инвариант про постоянные таймеры). Тикает ~8 мс: проверяет
    // `VideoPass::needs_redraw` и запрашивает перерисовку к моменту показа.
    let video_timer = Rc::new(slint::Timer::default());

    // Показ HUD + взвод таймера автоскрытия (2.5 с неактивности мыши).
    let wake_hud = {
        let weak = ui.as_weak();
        let timer = Rc::clone(&hud_hide_timer);
        Rc::new(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_hud_visible(true);
            arm_hud_hide(&timer, &weak);
        })
    };

    // Позднее связывание: запуск таймера опроса плеера (определяется ниже,
    // но нужен open_path и toggle-play уже сейчас).
    let start_audio_poll_slot: LateFnSlot = Rc::new(RefCell::new(None));
    let run_start_audio_poll = |slot: &LateFnSlot| {
        if let Some(start) = slot.borrow().as_ref() {
            start();
        }
    };

    // Запуск таймера перерисовки видео: ~8 мс проверка `needs_redraw`
    // (ранний кадр ждёт; кадр «на время» -> request_redraw к моменту
    // показа). Пока видео на паузе/закончилось — запросов нет.
    let start_video_timer: Rc<dyn Fn()> = {
        let timer = Rc::clone(&video_timer);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        Rc::new(move || {
            let renderer = Rc::clone(&renderer);
            let weak = weak.clone();
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(8),
                move || {
                    if renderer.borrow_mut().video_pass_mut().needs_redraw()
                        && let Some(ui) = weak.upgrade()
                    {
                        ui.window().request_redraw();
                    }
                },
            );
        })
    };

    // Открытие медиафайла: классификация, плейлист, декод/воспроизведение.
    let open_path: Rc<dyn Fn(PathBuf)> = {
        let ui = ui.as_weak();
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let playlist = Rc::clone(&playlist);
        let spawn_decode = Rc::clone(&spawn_decode);
        let audio_timer = Rc::clone(&audio_timer);
        let wake_hud = Rc::clone(&wake_hud);
        let start_audio_poll = Rc::clone(&start_audio_poll_slot);
        let video_timer = Rc::clone(&video_timer);
        let start_video_timer = Rc::clone(&start_video_timer);
        Rc::new(move |path: PathBuf| {
            let Some(ui) = ui.upgrade() else { return };
            tracing::info!(target: "app", path = %path.display(), "открытие медиафайла");
            match router::classify(&path) {
                Some(router::MediaKind::Image) => {
                    player.borrow_mut().stop();
                    audio_timer.stop();
                    video_timer.stop();
                    ui.set_has_audio(false);
                    ui.set_playing(false);
                    ui.set_track_title(String::new().into());
                    *playlist.borrow_mut() = router::Playlist::new_around(&path);
                    spawn_decode(path);
                    wake_hud();
                }
                Some(router::MediaKind::Audio) => {
                    // Скрыть старое изображение: обложка придёт из метаданных.
                    ui.set_has_image(false);
                    video_timer.stop();
                    renderer.borrow_mut().clear_image();
                    *playlist.borrow_mut() = router::Playlist::new_around(&path);

                    let title = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("аудио")
                        .to_string();
                    match player.borrow_mut().play(&path) {
                        Ok(()) => {
                            ui.set_has_audio(true);
                            ui.set_playing(true);
                            ui.set_file_title(title.clone().into());
                            ui.set_track_title(title.into());
                            ui.set_status_text(String::new().into());
                            ui.set_position_sec(0.0);
                            ui.set_position_text("0:00".into());
                            ui.set_duration_sec(0.0);
                            ui.set_duration_text("0:00".into());
                            wake_hud();
                            run_start_audio_poll(&start_audio_poll);
                            ui.window().request_redraw();
                        }
                        Err(err) => {
                            tracing::error!(target: "app", error = %err, "не удалось запустить воспроизведение");
                            ui.set_status_text(format!("Аудио: {err}").into());
                        }
                    }
                }
                Some(router::MediaKind::Video) => {
                    // Остановить предыдущее воспроизведение, скрыть картинку.
                    player.borrow_mut().stop();
                    audio_timer.stop();
                    video_timer.stop();
                    ui.set_has_image(false);
                    renderer.borrow_mut().clear_image();
                    // Смешанный плейлист (как для картинок/аудио): Next/Prev
                    // и авто-переключение по концу трека.
                    *playlist.borrow_mut() = router::Playlist::new_around(&path);

                    // Единый demux-поток открывает файл; аудиопоток (если
                    // есть) декодируется в общий AudioOutput/AudioClock.
                    // (Результат выносим из borrow_mut: match держит
                    // временный заём до конца веток.)
                    let opened = player.borrow_mut().play_video(&path);
                    match opened {
                        Ok(info) => {
                            ui.set_has_audio(info.has_audio);
                            // Подключить очередь кадров к VideoPass.
                            {
                                let p = player.borrow();
                                if let Some(session) = p.video_session() {
                                    let clock = p.clock().expect("аудиовыход создан play_video").clone();
                                    renderer.borrow_mut().video_pass_mut().set_source(
                                        render::video_pass::VideoSource {
                                            frame_rx: session.frame_rx.clone(),
                                            serial: Arc::clone(&session.serial),
                                            clock,
                                            has_audio_stream: session.audio_decoder.is_some(),
                                            info: info.clone(),
                                            ended: Arc::clone(&session.eof),
                                            path: path.clone(),
                                        },
                                    );
                                }
                            }
                            let title = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("видео")
                                .to_string();
                            ui.set_file_title(title.clone().into());
                            ui.set_track_title(title.into());
                            ui.set_status_text(String::new().into());
                            let dur = info.duration_us.unwrap_or(0);
                            ui.set_duration_sec(dur as f32 / 1.0e6);
                            ui.set_duration_text(fmt_time(dur).into());
                            ui.set_position_sec(0.0);
                            ui.set_position_text("0:00".into());
                            ui.set_playing(true);
                            wake_hud();
                            run_start_audio_poll(&start_audio_poll);
                            // Таймер перерисовки видео (кадры по A/V-часам).
                            start_video_timer();
                            ui.window().request_redraw();
                        }
                        Err(err) => {
                            tracing::error!(target: "app", error = %err, "не удалось открыть видео");
                            ui.set_status_text(format!("Видео: {err}").into());
                            ui.set_playing(false);
                        }
                    }
                }
                None => {
                    ui.set_status_text("Неподдерживаемый формат файла".into());
                }
            }
        })
    };

    // Смена трека плейлиста (Next/Prev/окончание трека).
    let advance_track: Rc<dyn Fn(isize)> = {
        let playlist = Rc::clone(&playlist);
        let open_path = Rc::clone(&open_path);
        Rc::new(move |dir| {
            let next = {
                let mut pl = playlist.borrow_mut();
                if dir >= 0 { pl.next().cloned() } else { pl.prev().cloned() }
            };
            if let Some(file) = next {
                open_path(file.path);
            }
        })
    };

    // Окончание трека: авто-переключение (или стоп для одиночного трека).
    let track_ended: Rc<dyn Fn()> = {
        let playlist = Rc::clone(&playlist);
        let player = Rc::clone(&player);
        let ui = ui.as_weak();
        let advance = Rc::clone(&advance_track);
        Rc::new(move || {
            let Some(ui) = ui.upgrade() else { return };
            tracing::debug!(target: "app", items = playlist.borrow().len(), "трек закончился: авто-переключение");
            if playlist.borrow().len() <= 1 {
                player.borrow_mut().stop();
                ui.set_playing(false);
                ui.set_position_sec(0.0);
                ui.set_position_text("0:00".into());
            } else {
                advance(1);
            }
        })
    };

    // Опрос плеера: события (Started/Ended/Error) + обновление таймлайна.
    // Таймер работает, пока трек играет; на паузе останавливается. Свойства
    // таймлайна обновляются только при видимом HUD (~12 Гц).
    let audio_poll = {
        let ui = ui.as_weak();
        let player = Rc::clone(&player);
        let timer = Rc::clone(&audio_timer);
        let track_ended = Rc::clone(&track_ended);
        let spawn_cover = Rc::clone(&spawn_cover_decode);
        move || {
            let Some(ui) = ui.upgrade() else { return };

            // Видео без аудиопотока: конец по кадровому EOF (с аудио конец
            // приходит через AudioEvent::Ended из потока декодирования).
            {
                let p = player.borrow();
                if p.has_video() && !p.video_has_audio() && p.video_ended() {
                    drop(p);
                    timer.stop();
                    ui.set_playing(false);
                    track_ended();
                    return;
                }
            }

            // События собираем под коротким borrow: обработка (track_ended →
            // advance → open_path) сама берёт player.borrow_mut() — RefCell
            // не должен быть занят.
            let events: Vec<player::AudioEvent> =
                player.borrow().events().try_iter().collect();
            for ev in events {
                match ev {
                    player::AudioEvent::Started { sample_rate, channels, duration_us, cover } => {
                        let dur = duration_us.unwrap_or(0);
                        ui.set_duration_sec(dur as f32 / 1.0e6);
                        ui.set_duration_text(fmt_time(dur).into());
                        tracing::debug!(
                            target: "app",
                            sample_rate,
                            channels,
                            duration_us = dur,
                            cover_bytes = cover.as_ref().map_or(0, |c| c.len()),
                            "аудио: трек запущен"
                        );
                        if let Some(cover) = cover {
                            tracing::info!(target: "app", bytes = cover.len(), "обложка: декодирование в рабочем потоке");
                            spawn_cover(cover);
                        }
                    }
                    player::AudioEvent::Error(msg) => {
                        ui.set_status_text(format!("Аудио: {msg}").into());
                        ui.set_playing(false);
                    }
                    player::AudioEvent::Ended => track_ended(),
                }
            }

            // Таймлайн — только когда HUD видим и трек играет.
            if ui.get_playing() && ui.get_hud_visible()
                && let Some(us) = player.borrow().position_us()
            {
                ui.set_position_sec(us as f32 / 1.0e6);
                ui.set_position_text(fmt_time(us).into());
            } else if !ui.get_playing() {
                // Пауза: таймер опроса не нужен.
                timer.stop();
            }
        }
    };

    // Запуск таймера опроса плеера (открытие аудио / снятие с паузы).
    let start_audio_poll: Rc<dyn Fn()> = {
        let timer = Rc::clone(&audio_timer);
        let poll = Rc::new(audio_poll);
        Rc::new(move || {
            let poll = Rc::clone(&poll);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(80),
                move || poll(),
            );
        })
    };
    *start_audio_poll_slot.borrow_mut() = Some(Rc::clone(&start_audio_poll));

    // ---- Коллбэки UI ----
    {
        let open_path = Rc::clone(&open_path);
        ui.on_open_file(move || {
            if let Some(path) = pick_file() {
                tracing::info!(target: "app", path = %path.display(), "выбран файл в диалоге");
                open_path(path);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_minimize_requested(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_maximize_requested(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window()
                    .with_winit_window(|w| w.set_maximized(!w.is_maximized()));
            }
        });
    }
    ui.on_close_requested(|| {
        let _ = slint::quit_event_loop();
    });
    {
        let weak = ui.as_weak();
        ui.on_no_frame_changed(move |no_frame| {
            if let Some(ui) = weak.upgrade() {
                ui.window()
                    .with_winit_window(|w| w.set_decorations(!no_frame));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_start_drag(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    if let Err(err) = w.drag_window() {
                        tracing::warn!(target: "app", error = %err, "drag_window не удался");
                    }
                });
            }
        });
    }

    // ---- Ввод: зум / панорамирование / сброс вида ----
    // Координаты из Slint — логические пиксели; рендер работает в физических,
    // поэтому умножаем на scale_factor окна. Каждый ввод — один request_redraw.
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_zoom_at(move |factor, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = ui.window().scale_factor();
            renderer.borrow_mut().zoom_at(factor, x * scale, y * scale);
            ui.window().request_redraw();
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_pan_by(move |dx, dy| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = ui.window().scale_factor();
            renderer.borrow_mut().pan_by(dx * scale, dy * scale);
            ui.window().request_redraw();
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_reset_view(move || {
            let Some(ui) = weak.upgrade() else { return };
            renderer.borrow_mut().reset_view();
            ui.window().request_redraw();
        });
    }

    // ---- Управление плеером ----
    {
        let player = Rc::clone(&player);
        let timer = Rc::clone(&audio_timer);
        let video_timer = Rc::clone(&video_timer);
        let start_audio_poll = Rc::clone(&start_audio_poll);
        let start_video_timer = Rc::clone(&start_video_timer);
        let weak = ui.as_weak();
        ui.on_toggle_play(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut player = player.borrow_mut();
            if ui.get_playing() {
                player.pause();
                ui.set_playing(false);
                timer.stop(); // пауза — таймер таймлайна не нужен
                // Видео: перерисовки на паузе не запрашиваются (сон).
                if player.has_video() {
                    video_timer.stop();
                }
            } else {
                // Трек на конце — начать с нуля.
                let dur_us = (ui.get_duration_sec() * 1.0e6) as u64;
                let pos = player.position_us().unwrap_or(0);
                if dur_us > 0 && pos.saturating_add(500_000) >= dur_us {
                    let _ = player.seek(0);
                    ui.set_position_sec(0.0);
                    ui.set_position_text("0:00".into());
                }
                player.resume();
                ui.set_playing(true);
                start_audio_poll();
                if player.has_video() {
                    start_video_timer();
                    ui.window().request_redraw();
                }
            }
        });
    }
    {
        let advance = Rc::clone(&advance_track);
        ui.on_next_track(move || advance(1));
        let advance = Rc::clone(&advance_track);
        ui.on_prev_track(move || advance(-1));
    }
    {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_seek_to(move |sec| {
            let Some(ui) = weak.upgrade() else { return };
            let us = (sec.max(0.0) * 1.0e6) as u64;
            let _ = player.borrow_mut().seek(us);
            // Видео: сброс локальных Instant-часов (кадры нового поколения).
            renderer.borrow_mut().video_pass_mut().on_seek();
            ui.set_position_sec(sec.max(0.0));
            ui.set_position_text(fmt_time(us).into());
            ui.window().request_redraw();
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_set_volume(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let v = v.clamp(0.0, 1.0);
            player.borrow().set_volume(v);
            ui.set_volume(v);
            if v > 0.0 && ui.get_muted() {
                player.borrow().set_muted(false);
                ui.set_muted(false);
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_toggle_mute(move || {
            let Some(ui) = weak.upgrade() else { return };
            let muted = !ui.get_muted();
            player.borrow().set_muted(muted);
            ui.set_muted(muted);
        });
    }

    ui.show()?;

    // Явный курсор по умолчанию на старте (Wayland может дать произвольный).
    ui.window().with_winit_window(|w| {
        w.set_cursor(Cursor::Icon(CursorIcon::Default));
    });

    // Первый отрисованный кадр: RedrawRequested из winit event loop;
    // там же перехват drag-and-drop (до обработки Slint'ом) и мышь для HUD.
    let first_frame = Rc::new(Cell::new(false));
    let flag = Rc::clone(&first_frame);
    let open_path_drop = Rc::clone(&open_path);
    let wake_hud_mouse = Rc::clone(&wake_hud);
    ui.window().on_winit_window_event(move |slint_window, event| {
        match event {
            winit::event::WindowEvent::RedrawRequested => {
                if !flag.get() {
                    flag.set(true);
                    tracing::info!(
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "первый кадр отрисован"
                    );
                }
            }
            winit::event::WindowEvent::DroppedFile(path) => {
                tracing::info!(target: "app", path = %path.display(), "drag-and-drop: файл получен");
                open_path_drop(path.clone());
                slint_window.request_redraw();
                return EventResult::PreventDefault;
            }
            // Любая активность мыши: показать HUD и перевзвести автоскрытие.
            winit::event::WindowEvent::CursorMoved { .. }
            | winit::event::WindowEvent::MouseInput { .. } => {
                wake_hud_mouse();
            }
            _ => {}
        }
        EventResult::Propagate
    });

    // ---- CLI-аргумент: путь к медиафайлу ----
    if let Some(arg) = std::env::args().nth(1) {
        let path = PathBuf::from(arg);
        tracing::info!(target: "app", path = %path.display(), "медиафайл из CLI-аргумента");
        open_path(path);
    }

    ui.run()?;
    Ok(())
}
