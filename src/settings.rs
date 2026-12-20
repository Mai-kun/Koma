//! Глобальные настройки приложения (Этап 4).
//!
//! Единая точка состояния, доступная и UI, и рендер-пути:
//! - «горячие» значения (пресет качества, дебандинг/дизеринг, HWAccel, режим
//!   субтитров) — атомики: читаются на каждый кадр в `VideoPass` и демульти-
//!   плексоре без блокировок;
//! - редкие изменения (пользовательские шейдеры, ICC-профиль) — под
//!   `Mutex` + флаги «грязного» состояния: `VideoPass` перечитывает их на
//!   ближайшем кадре. Файлы шейдеров/ICC читаются в рабочих потоках (UI-поток
//!   не читает диск — инвариант AGENT.md №3), байты кладутся сюда же.
//!
//! Панель настроек (`ui/settings.slint`) и горячие клавиши пишут сюда;
//! `VideoPass` и `video_dec` читают.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// Пресет качества `libplacebo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    /// Быстрый рендер (билинейные скейлеры, минимум шейдинга).
    Fast = 0,
    /// Дефолт libplacebo (spline36, дебандинг, дизеринг).
    Default = 1,
    /// Высокое качество (EWA Lanczos, повышенная точность).
    High = 2,
}

impl Quality {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Fast,
            2 => Self::High,
            _ => Self::Default,
        }
    }
}

/// Режим субтитров (кодуется в `AtomicU8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubMode {
    /// Полный рендер libass (`ass_render_frame` -> атлас -> `pl_overlay`).
    FullAss = 0,
    /// Облегчённый рендер: тяжёлые теги (`\blur`, `\be`, `\t`, векторные
    /// рисунки) вырезаются перед подачей в libass.
    SimplifiedAss = 1,
    /// Без рендера libass: чистый текст передаётся в Slint UI.
    PlainText = 2,
    /// Субтитры выключены: декодер/рендерер не тратят ресурсы.
    Off = 3,
}

impl SubMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::FullAss,
            1 => Self::SimplifiedAss,
            2 => Self::PlainText,
            _ => Self::Off,
        }
    }

    /// Следующий режим по циклу (клавиша `S`).
    pub fn next(self) -> Self {
        match self {
            Self::FullAss => Self::SimplifiedAss,
            Self::SimplifiedAss => Self::PlainText,
            Self::PlainText => Self::Off,
            Self::Off => Self::FullAss,
        }
    }
}

/// Готовые к разбору шейдеры (прочитаны рабочим потоком).
pub struct ShaderSource {
    pub name: String,
    pub data: Vec<u8>,
}

pub struct Settings {
    quality: AtomicU8,
    deband: AtomicBool,
    dither: AtomicBool,
    hwaccel: AtomicBool,
    sub_mode: AtomicU8,
    /// Пользовательские шейдеры: путь + прочитанные байты (или None, пока
    /// рабочий поток не прочитал).
    shaders: Mutex<Vec<(PathBuf, Option<ShaderSource>)>>,
    shaders_dirty: AtomicBool,
    /// ICC-профиль монитора: путь + прочитанные байты.
    icc: Mutex<Option<(PathBuf, Vec<u8>)>>,
    icc_dirty: AtomicBool,
}

static SETTINGS: Settings = Settings::new();

impl Settings {
    const fn new() -> Self {
        Self {
            quality: AtomicU8::new(1),
            deband: AtomicBool::new(true),
            dither: AtomicBool::new(true),
            hwaccel: AtomicBool::new(true),
            sub_mode: AtomicU8::new(0),
            shaders: Mutex::new(Vec::new()),
            shaders_dirty: AtomicBool::new(false),
            icc: Mutex::new(None),
            icc_dirty: AtomicBool::new(false),
        }
    }

    pub fn quality(&self) -> Quality {
        Quality::from_u8(self.quality.load(Ordering::Relaxed))
    }

    pub fn set_quality(&self, q: Quality) {
        self.quality.store(q as u8, Ordering::Relaxed);
    }

    pub fn deband(&self) -> bool {
        self.deband.load(Ordering::Relaxed)
    }

    pub fn set_deband(&self, v: bool) {
        self.deband.store(v, Ordering::Relaxed);
    }

    pub fn dither(&self) -> bool {
        self.dither.load(Ordering::Relaxed)
    }

    pub fn set_dither(&self, v: bool) {
        self.dither.store(v, Ordering::Relaxed);
    }

    pub fn hwaccel(&self) -> bool {
        self.hwaccel.load(Ordering::Relaxed)
    }

    pub fn set_hwaccel(&self, v: bool) {
        self.hwaccel.store(v, Ordering::Relaxed);
    }

    pub fn sub_mode(&self) -> SubMode {
        SubMode::from_u8(self.sub_mode.load(Ordering::Relaxed))
    }

    pub fn set_sub_mode(&self, m: SubMode) {
        self.sub_mode.store(m as u8, Ordering::Relaxed);
    }

    pub fn cycle_sub_mode(&self) -> SubMode {
        let next = self.sub_mode().next();
        self.set_sub_mode(next);
        next
    }

    /// Список путей пользовательских шейдеров (для UI).
    pub fn shader_paths(&self) -> Vec<PathBuf> {
        self.shaders
            .lock()
            .map(|s| s.iter().map(|(p, _)| p.clone()).collect())
            .unwrap_or_default()
    }

    /// Добавить шейдер (байты читает рабочий поток; сюда кладут результат).
    pub fn push_shader(&self, path: PathBuf, data: Option<ShaderSource>) {
        if let Ok(mut s) = self.shaders.lock() {
            s.push((path, data));
        }
        self.shaders_dirty.store(true, Ordering::Relaxed);
    }

    /// Очистить список шейдеров.
    pub fn clear_shaders(&self) {
        if let Ok(mut s) = self.shaders.lock() {
            s.clear();
        }
        self.shaders_dirty.store(true, Ordering::Relaxed);
    }

    /// Уведомить рендер о готовности новых байтов (рабочий поток дочитал).
    pub fn mark_shaders_dirty(&self) {
        self.shaders_dirty.store(true, Ordering::Relaxed);
    }

    /// Рендер-путь: забрать и разобрать «грязные» шейдеры (только байты,
    /// готовые к `pl_mpv_user_shader_parse`).
    pub fn take_dirty_shaders(&self) -> Option<Vec<ShaderSource>> {
        let dirty = self.shaders_dirty.swap(false, Ordering::Relaxed);
        if !dirty {
            return None;
        }
        self.shaders.lock().ok().map(|s| {
            s.iter()
                .filter_map(|(_, d)| {
                    d.as_ref().map(|src| ShaderSource {
                        name: src.name.clone(),
                        data: src.data.clone(),
                    })
                })
                .collect()
        })
    }

    pub fn invalidate_gpu_resources(&self) {
        self.mark_shaders_dirty();
        self.icc_dirty.store(true, Ordering::Relaxed);
    }

    pub fn icc_path(&self) -> Option<PathBuf> {
        self.icc
            .lock()
            .ok()
            .and_then(|i| i.as_ref().map(|(p, _)| p.clone()))
    }

    /// Установить ICC-профиль (байты читает рабочий поток).
    pub fn set_icc(&self, path: Option<PathBuf>, data: Option<Vec<u8>>) {
        if let Ok(mut i) = self.icc.lock() {
            match (path, data) {
                (Some(p), Some(d)) => *i = Some((p, d)),
                (Some(p), None) => *i = Some((p, Vec::new())),
                (None, _) => *i = None,
            }
        }
        self.icc_dirty.store(true, Ordering::Relaxed);
    }

    /// Рендер-путь: забрать «грязный» ICC-профиль (если есть готовые байты).
    /// Возвращает `Some(Some((path, bytes)))` — новый профиль; `Some(None)` —
    /// профиль снят; `None` — изменений нет.
    pub fn take_dirty_icc(&self) -> Option<Option<(PathBuf, Vec<u8>)>> {
        if !self.icc_dirty.swap(false, Ordering::Relaxed) {
            return None;
        }
        self.icc.lock().ok().map(|i| {
            i.as_ref().and_then(|(p, d)| {
                if d.is_empty() {
                    None // байты ещё не дочитаны — трактуем как «снят»
                } else {
                    Some((p.clone(), d.clone()))
                }
            })
        })
    }
}

/// Публичный доступ к глобальным настройкам.
pub fn global() -> &'static Settings {
    &SETTINGS
}

#[test]
fn gpu_updates_distinguish_clear_from_unchanged() {
    let settings = Settings::new();
    assert!(settings.take_dirty_shaders().is_none());
    settings.push_shader(
        "test".into(),
        Some(ShaderSource {
            name: "test".into(),
            data: vec![1],
        }),
    );
    settings.set_icc(Some("test.icc".into()), Some(vec![2]));
    assert_eq!(settings.take_dirty_shaders().unwrap().len(), 1);
    assert!(settings.take_dirty_icc().unwrap().is_some());
    settings.invalidate_gpu_resources();
    assert_eq!(settings.take_dirty_shaders().unwrap()[0].data, [1]);
    assert_eq!(settings.take_dirty_icc().unwrap().unwrap().1, [2]);
    settings.clear_shaders();
    assert!(settings.take_dirty_shaders().unwrap().is_empty());
    assert!(settings.take_dirty_shaders().is_none());
}
