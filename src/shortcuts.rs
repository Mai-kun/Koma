//! Local accelerators. Slint owns focus, modal interception and press/release
//! gestures. The table maps a single key press to one existing command.
use slint::platform::Key;
use std::collections::BTreeMap;

type Bindings = BTreeMap<String, String>;

// Bits correspond to MainWindow.media-mode. Global also includes the empty window.
const IMAGE: u8 = 1 << 1;
const AUDIO: u8 = 1 << 2;
const VIDEO: u8 = 1 << 3;
const MEDIA: u8 = IMAGE | AUDIO | VIDEO;
const GLOBAL: u8 = 1 | MEDIA;

pub struct Action {
    pub id: &'static str,
    pub name: &'static str,
    modes: u8,
    defaults: &'static [&'static str],
    repeat: bool,
}

const fn action(
    id: &'static str,
    name: &'static str,
    modes: u8,
    defaults: &'static [&'static str],
    repeat: bool,
) -> Action {
    Action {
        id,
        name,
        modes,
        defaults,
        repeat,
    }
}

pub const ACTIONS: &[Action] = &[
    action("open-file", "Открыть файл", GLOBAL, &["O"], false),
    action("paste-file", "Вставить файл", GLOBAL, &["Ctrl+V"], false),
    action("settings-toggle", "Настройки", GLOBAL, &["C"], false),
    action("info-toggle", "Характеристики", GLOBAL, &["I"], false),
    action(
        "toggle-fullscreen",
        "Полный экран",
        GLOBAL,
        &["F", "F11"],
        false,
    ),
    action("show-queue", "Очередь файлов", MEDIA, &["Ctrl+L"], false),
    action("prev-folder", "Предыдущий файл", MEDIA, &["PageUp"], true),
    action("next-folder", "Следующий файл", MEDIA, &["PageDown"], true),
    action(
        "toggle-play",
        "Пауза / продолжить",
        MEDIA,
        &["Space"],
        false,
    ),
    action(
        "toggle-list",
        "Лента / список",
        IMAGE | AUDIO,
        &["T"],
        false,
    ),
    action("volume-up", "Громче", GLOBAL, &["Up"], true),
    action("volume-down", "Тише", GLOBAL, &["Down"], true),
    action("toggle-mute", "Выключить звук", GLOBAL, &["M"], false),
    action("prev-image", "Предыдущее фото", IMAGE, &["Left"], true),
    action("next-image", "Следующее фото", IMAGE, &["Right"], true),
    action("rotate-cw", "Повернуть вправо", IMAGE, &["R"], false),
    action("rotate-ccw", "Повернуть влево", IMAGE, &["Shift+R"], false),
    action("flip-h", "Отразить по горизонтали", IMAGE, &["H"], false),
    action("flip-v", "Отразить по вертикали", IMAGE, &["V"], false),
    action("zoom-100", "Масштаб 100%", IMAGE, &["1"], false),
    action("crop-toggle", "Кадрировать фото", IMAGE, &["X"], false),
    action("eyedropper-toggle", "Пипетка", IMAGE, &["K"], false),
    action("copy-image", "Копировать фото", IMAGE, &["Ctrl+C"], false),
    action(
        "copy-correction",
        "Копировать цвет",
        IMAGE,
        &["Ctrl+Shift+C"],
        false,
    ),
    action(
        "paste-correction",
        "Вставить цвет",
        IMAGE,
        &["Ctrl+Shift+V"],
        false,
    ),
    action("save-direct", "Сохранить", IMAGE, &["Ctrl+S"], false),
    action("save-as", "Сохранить как…", IMAGE, &["Ctrl+Shift+S"], false),
    action("undo-edit", "Отменить правку", IMAGE, &["Ctrl+Z"], true),
    action(
        "redo-edit",
        "Повторить правку",
        IMAGE,
        &["Ctrl+Y", "Ctrl+Shift+Z"],
        true,
    ),
    action("rename", "Переименовать", IMAGE, &["F2"], false),
    action("delete-file", "В корзину", IMAGE, &["Delete"], false),
    action("seek-back", "Назад на 5 с", AUDIO | VIDEO, &["Left"], true),
    action(
        "seek-forward",
        "Вперёд на 5 с",
        AUDIO | VIDEO,
        &["Right"],
        true,
    ),
    action(
        "seek-back-long",
        "Назад на 30 с",
        AUDIO | VIDEO,
        &["Shift+Left"],
        true,
    ),
    action(
        "seek-forward-long",
        "Вперёд на 30 с",
        AUDIO | VIDEO,
        &["Shift+Right"],
        true,
    ),
    action(
        "step-back",
        "Предыдущий кадр",
        VIDEO,
        &[",", "Shift+,"],
        true,
    ),
    action(
        "step-forward",
        "Следующий кадр",
        VIDEO,
        &[".", "Shift+."],
        true,
    ),
    action("point-a", "Точка A", VIDEO, &["["], false),
    action("point-b", "Точка B", VIDEO, &["]"], false),
    action("cycle-audio", "Сменить аудиодорожку", VIDEO, &["A"], false),
    action("cycle-subtitles", "Сменить субтитры", VIDEO, &["U"], false),
    action("cycle-sub-mode", "Режим субтитров", VIDEO, &["S"], false),
    action(
        "video-diagnostics",
        "Статистика видео",
        VIDEO,
        &["D"],
        false,
    ),
    action("chapters", "Главы", VIDEO, &["G"], false),
    action(
        "prev-chapter",
        "Предыдущая глава",
        VIDEO,
        &["Ctrl+PageUp"],
        true,
    ),
    action(
        "next-chapter",
        "Следующая глава",
        VIDEO,
        &["Ctrl+PageDown"],
        true,
    ),
    action(
        "video-export",
        "Обрезка и экспорт видео",
        VIDEO,
        &["Ctrl+E"],
        false,
    ),
    action(
        "snapshot-display",
        "Видео без интерфейса",
        VIDEO,
        &[],
        false,
    ),
    action("snapshot", "Снимок кадра", VIDEO, &["F12"], false),
    action(
        "snapshot-source",
        "Исходный кадр",
        VIDEO,
        &["Shift+F12"],
        false,
    ),
];

const NAMED: &[(Key, &str)] = &[
    (Key::LeftArrow, "Left"),
    (Key::RightArrow, "Right"),
    (Key::UpArrow, "Up"),
    (Key::DownArrow, "Down"),
    (Key::PageUp, "PageUp"),
    (Key::PageDown, "PageDown"),
    (Key::Home, "Home"),
    (Key::End, "End"),
    (Key::Insert, "Insert"),
    (Key::Delete, "Delete"),
    (Key::F1, "F1"),
    (Key::F2, "F2"),
    (Key::F3, "F3"),
    (Key::F4, "F4"),
    (Key::F5, "F5"),
    (Key::F6, "F6"),
    (Key::F7, "F7"),
    (Key::F8, "F8"),
    (Key::F9, "F9"),
    (Key::F10, "F10"),
    (Key::F11, "F11"),
    (Key::F12, "F12"),
];

fn valid(chord: &str) -> bool {
    let mut key = chord;
    for modifier in ["Ctrl+", "Shift+", "Alt+"] {
        key = key.strip_prefix(modifier).unwrap_or(key);
    }
    key == "Space"
        || NAMED.iter().any(|&(_, name)| key == name)
        || matches!(
            key.as_bytes(),
            [b'A'..=b'Z' | b'0'..=b'9' | b',' | b'.' | b'[' | b']' | b'-' | b'=']
        )
}

/// Store logical keys, not platform scan codes. Keep the existing Russian
/// aliases, including О for Open. Some backends send control codes for Ctrl+C.
pub fn capture(text: &str, ctrl: bool, shift: bool, alt: bool) -> Option<String> {
    let mut chars = text.chars();
    let key = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let mut chord = String::new();
    if ctrl {
        chord.push_str("Ctrl+");
    }
    if shift {
        chord.push_str("Shift+");
    }
    if alt {
        chord.push_str("Alt+");
    }
    if let Some((_, name)) = NAMED.iter().find(|(code, _)| char::from(*code) == key) {
        chord.push_str(name);
    } else if key == ' ' {
        chord.push_str("Space");
    } else {
        let letter = match key {
            '\u{1}'..='\u{1a}' if ctrl && !matches!(key, '\u{8}'..='\u{a}' | '\r') => {
                (key as u8 + b'@') as char
            }
            '<' => ',',
            '>' => '.',
            '{' => '[',
            '}' => ']',
            c if c.is_ascii() => c.to_ascii_uppercase(),
            c => {
                let upper = c.to_uppercase().next()?;
                "ЙЦУКЕНГШЩЗХЪФЫВАПРОЛДЯЧСМИТЬБЮ"
                    .chars()
                    .zip("QWERTYUIOP[]ASDFGHOKLZXCVBNM,.".chars())
                    .find(|(ru, _)| upper == *ru)?
                    .1
            }
        };
        chord.push(letter);
    }
    valid(&chord).then_some(chord)
}

fn lookup(id: &str) -> Option<&'static Action> {
    ACTIONS.iter().find(|a| a.id == id)
}

impl Action {
    fn matches(&self, map: &Bindings, key: &str) -> bool {
        match map.get(self.id) {
            Some(custom) => !custom.is_empty() && key == custom,
            None => self.defaults.contains(&key),
        }
    }

    fn conflict(&self, map: &Bindings, key: &str) -> Option<&'static Action> {
        ACTIONS.iter().find(|other| {
            other.id != self.id && other.modes & self.modes != 0 && other.matches(map, key)
        })
    }
}

pub fn label(map: &Bindings, id: &str) -> String {
    lookup(id)
        .map(|a| {
            map.get(id)
                .cloned()
                .unwrap_or_else(|| a.defaults.join(" / "))
        })
        .unwrap_or_default()
}

pub fn resolve(
    map: &Bindings,
    text: &str,
    ctrl: bool,
    shift: bool,
    alt: bool,
    repeat: bool,
    mode: i32,
) -> &'static str {
    let Some(key) = capture(text, ctrl, shift, alt) else {
        return "";
    };
    if !(0..=3).contains(&mode) {
        return "";
    }
    ACTIONS
        .iter()
        .find(|a| a.modes & (1 << mode) != 0 && (!repeat || a.repeat) && a.matches(map, &key))
        .map_or("", |a| a.id)
}

/// None restores all default aliases. Some("") explicitly unbinds the action.
pub fn assign(map: &mut Bindings, id: &str, key: Option<&str>) -> Result<(), String> {
    let action = lookup(id).ok_or("Неизвестная команда")?;
    let chords = if key.is_some() {
        key.as_slice()
    } else {
        action.defaults
    };
    for &chord in chords {
        if !chord.is_empty() && !valid(chord) {
            return Err("Недоступное сочетание клавиш".into());
        }
        if let Some(other) = action.conflict(map, chord) {
            return Err(format!("{chord} — «{}»", other.name));
        }
    }
    if let Some(chord) = key {
        map.insert(id.to_owned(), chord.to_owned());
    } else {
        map.remove(id);
    }
    Ok(())
}

/// A manual edit can swap two keys. Check the entire mapping together, then
/// recheck after each fallback as a restored default may itself be occupied.
pub fn sanitize(map: &mut Bindings) -> bool {
    let len = map.len();
    while let Some(action) = ACTIONS.iter().find(|a| {
        map.get(a.id)
            .is_some_and(|key| !key.is_empty() && (!valid(key) || a.conflict(map, key).is_some()))
    }) {
        map.remove(action.id);
    }
    map.len() != len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_export_is_scoped_and_rebindable() {
        let mut map = Bindings::new();
        for mode in 0..3 {
            assert_eq!(resolve(&map, "e", true, false, false, false, mode), "");
        }
        assert_eq!(
            resolve(&map, "\u{5}", true, false, false, false, 3),
            "video-export"
        );
        assert_eq!(resolve(&map, "e", true, false, false, true, 3), "");
        assign(&mut map, "video-export", Some("F6")).unwrap();
        assert_eq!(resolve(&map, "e", true, false, false, false, 3), "");
        assert_eq!(
            resolve(
                &map,
                &char::from(Key::F6).to_string(),
                false,
                false,
                false,
                false,
                3
            ),
            "video-export"
        );
        assign(&mut map, "video-export", None).unwrap();
        assert_eq!(
            resolve(&map, "e", true, false, false, false, 3),
            "video-export"
        );
    }

    #[test]
    fn every_default_is_unambiguous_within_its_modes() {
        let map = Bindings::new();
        for action in ACTIONS {
            assert_eq!(lookup(action.id).unwrap().name, action.name);
            for key in action.defaults {
                assert!(valid(key), "{key}");
                assert!(action.conflict(&map, key).is_none(), "{key}");
            }
        }
        let right = char::from(Key::RightArrow).to_string();
        assert_eq!(
            resolve(&map, &right, false, false, false, true, 1),
            "next-image"
        );
        assert_eq!(
            resolve(&map, &right, false, true, false, true, 2),
            "seek-forward-long"
        );
        assert_eq!(resolve(&map, &right, false, false, false, false, 0), "");
        assert_eq!(resolve(&map, "с", false, false, false, true, 1), "");
        assert_eq!(
            resolve(&map, "о", false, false, false, false, 0),
            "open-file"
        );
        assert_eq!(
            resolve(&map, "\u{13}", true, true, false, false, 1),
            "save-as"
        );
        assert_eq!(
            resolve(&map, "Ы", true, false, false, false, 1),
            "save-direct"
        );
        assert_eq!(resolve(&map, "s", true, false, false, false, 3), "");
        assert_eq!(
            resolve(&map, "Ю", false, true, false, false, 3),
            "step-forward"
        );
        assert_eq!(resolve(&map, "M", false, false, true, false, 1), "");
    }

    #[test]
    fn assignment_and_reset_respect_scopes_and_aliases() {
        let mut map = Bindings::new();
        assert!(assign(&mut map, "snapshot", Some("F11")).is_err());
        assign(&mut map, "toggle-fullscreen", Some("")).unwrap();
        assign(&mut map, "snapshot", Some("F11")).unwrap();
        assert!(assign(&mut map, "toggle-fullscreen", None).is_err());
        assert!(label(&map, "toggle-fullscreen").is_empty());
        assign(&mut map, "snapshot", None).unwrap();
        assign(&mut map, "toggle-fullscreen", None).unwrap();
        assert_eq!(map, Bindings::new());
        assign(&mut map, "snapshot", Some("Ctrl+S")).unwrap();
        let mut restored: Bindings =
            serde_json::from_slice(&serde_json::to_vec(&map).unwrap()).unwrap();
        assert!(!sanitize(&mut restored));
        assert_eq!(
            resolve(&restored, "s", true, false, false, false, 3),
            "snapshot"
        );
        assert_eq!(
            resolve(&restored, "s", true, false, false, false, 1),
            "save-direct"
        );
    }

    #[test]
    fn invalid_config_cannot_steal_a_binding_or_break_unrelated_commands() {
        let mut map = Bindings::from([
            ("future".into(), "C".into()),
            ("settings-toggle".into(), "I".into()),
            ("info-toggle".into(), "C".into()),
            ("open-file".into(), "Ctrl+Ctrl+X".into()),
            ("toggle-play".into(), "O".into()),
        ]);
        assert!(sanitize(&mut map));
        assert_eq!(label(&map, "open-file"), "O");
        assert_eq!(label(&map, "toggle-play"), "Space");
        assert_eq!(
            resolve(&map, "C", false, false, false, false, 3),
            "info-toggle"
        );
        assert_eq!(map["future"], "C");
        assert!(capture("\\", false, false, false).is_none());
    }
}
