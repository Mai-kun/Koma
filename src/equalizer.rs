//! EQ controls, saved curves and their shared projection. Presets contain dB
//! values only. Loading a curve preserves bypass, volume, speed and edit state.
use crate::audio::dsp::EqPreset as Builtin;
use crate::player::Player;
use crate::preferences::{EqPreset, MAX_PRESETS, Preferences, valid_name};
use crate::profile::Profile;
use crate::{MainWindow, Options};
use slint::{ComponentHandle, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

const BUILTINS: [Builtin; 7] = [
    Builtin::Flat,
    Builtin::BassBoost,
    Builtin::Vocal,
    Builtin::Rock,
    Builtin::Electronic,
    Builtin::Classical,
    Builtin::Night,
];

fn curve(player: &Player) -> EqPreset {
    EqPreset {
        preamp: player.preamp(),
        bands: std::array::from_fn(|i| player.eq_band(i)),
    }
}

fn apply(player: &Player, preamp: f32, bands: [f32; 10]) {
    player.set_preamp(preamp);
    for (i, db) in bands.into_iter().enumerate() {
        player.set_eq_band(i, db);
    }
}

fn project(ui: &MainWindow, eq: &EqPreset, enabled: bool) {
    let active = BUILTINS
        .iter()
        .position(|p| p.values() == (eq.preamp, eq.bands));
    ui.set_audio_eq_enabled(enabled);
    ui.set_audio_eq_active(enabled && active != Some(0));
    ui.set_audio_eq_preset(active.map_or(-1, |i| i as i32));
    ui.set_audio_eq_preamp((eq.preamp + 12.0) / 24.0);
    ui.set_audio_eq_preamp_text(format!("{:+.1} dB", eq.preamp).into());
    let levels = eq.bands.map(|db| (db + 12.0) / 24.0);
    let labels = eq.bands.map(|db| SharedString::from(format!("{db:+.1}")));
    ui.set_audio_eq_bands(Rc::new(VecModel::from(Vec::from(levels))).into());
    ui.set_audio_eq_band_texts(Rc::new(VecModel::from(Vec::from(labels))).into());
}

fn list(ui: &MainWindow, prefs: &Preferences) {
    let names = prefs
        .presets
        .keys()
        .map(|name| SharedString::from(name.as_str()))
        .collect::<Vec<_>>();
    ui.global::<Options>()
        .set_presets(Rc::new(VecModel::from(names)).into());
}

pub fn restore(ui: &MainWindow, profile: &Profile, player: &Player) {
    let prefs = profile.read();
    player.set_eq_enabled(prefs.eq_enabled);
    apply(player, prefs.preamp, prefs.bands);
    project(ui, &curve(player), player.is_eq_enabled());
    list(ui, &prefs);
}

fn check_name(prefs: &Preferences, name: &str) -> Result<(), &'static str> {
    if !valid_name(name) {
        return Err("Введите название от 1 до 64 символов.");
    }
    if prefs.presets.len() >= MAX_PRESETS && !prefs.presets.contains_key(name) {
        return Err("Все 32 места заняты. Удалите или замените один из пресетов.");
    }
    Ok(())
}

pub fn install(ui: &MainWindow, profile: &Rc<Profile>, player: &Rc<RefCell<Player>>) {
    let weak = ui.as_weak();
    let profile = profile.clone();
    let player = player.clone();
    let changed = {
        let weak = weak.clone();
        let profile = profile.clone();
        let player = player.clone();
        move |edit: &dyn Fn(&Player)| {
            let Some(ui) = weak.upgrade() else { return };
            let player = player.borrow();
            edit(&player);
            let eq = curve(&player);
            let enabled = player.is_eq_enabled();
            profile.change(|prefs| {
                prefs.bands = eq.bands;
                prefs.preamp = eq.preamp;
                prefs.eq_enabled = enabled;
            });
            project(&ui, &eq, enabled);
        }
    };
    let toggle = changed.clone();
    ui.on_audio_eq_toggle_enabled(move || toggle(&|p| p.set_eq_enabled(!p.is_eq_enabled())));
    let select = changed.clone();
    ui.on_audio_eq_select_preset(move |id| {
        if let Some(&preset) = BUILTINS.get(id as usize) {
            select(&|p| p.apply_eq_preset(preset));
        }
    });
    let reset = ui.as_weak();
    ui.on_audio_eq_reset_all(move || {
        if let Some(ui) = reset.upgrade() {
            ui.invoke_audio_eq_select_preset(0);
        }
    });
    let preamp = changed.clone();
    ui.on_audio_eq_preamp_changed(move |v| preamp(&|p| p.set_preamp(v * 24.0 - 12.0)));
    let reset = ui.as_weak();
    ui.on_audio_eq_preamp_reset(move || {
        if let Some(ui) = reset.upgrade() {
            ui.invoke_audio_eq_preamp_changed(0.5);
        }
    });
    let band = changed.clone();
    ui.on_audio_eq_band_changed(move |idx, v| {
        if (0..10).contains(&idx) {
            band(&|p| p.set_eq_band(idx as usize, v * 24.0 - 12.0));
        }
    });
    let reset = ui.as_weak();
    ui.on_audio_eq_band_reset(move |idx| {
        if let Some(ui) = reset.upgrade() {
            ui.invoke_audio_eq_band_changed(idx, 0.5);
        }
    });
    ui.global::<Options>().on_preset(move |name, op| {
        let Some(ui) = weak.upgrade() else { return };
        let name = name.trim();
        let notice = match op {
            0 => {
                let Some(eq) = profile.read().presets.get(name).cloned() else {
                    return;
                };
                changed(&|p| apply(p, eq.preamp, eq.bands));
                "Пресет применён"
            }
            1 => {
                if let Err(message) = check_name(&profile.read(), name) {
                    ui.global::<Options>().set_notice(message.into());
                    return;
                }
                profile.change(|prefs| {
                    prefs
                        .presets
                        .insert(name.to_owned(), curve(&player.borrow()));
                });
                "Пресет добавлен в настройки"
            }
            2 => {
                profile.change(|prefs| {
                    prefs.presets.remove(name);
                });
                "Пресет удалён"
            }
            _ => return,
        };
        list(&ui, &profile.read());
        ui.global::<Options>().set_notice(notice.into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_curve_round_trips_without_changing_transport_or_bypass() {
        let player = Player::new();
        player.apply_eq_preset(Builtin::Night);
        player.set_eq_band(4, 2.5);
        let mut prefs = Preferences::default();
        prefs.presets.insert("Ночь".into(), curve(&player));
        let bytes = serde_json::to_vec(&prefs).unwrap();
        let mut restored: Preferences = serde_json::from_slice(&bytes).unwrap();
        restored.validate();
        let recalled = &restored.presets["Ночь"];
        let other = Player::new();
        other.set_speed(1.5);
        other.set_eq_enabled(false);
        apply(&other, recalled.preamp, recalled.bands);
        assert_eq!(curve(&other), curve(&player));
        assert!(!other.is_eq_enabled());
        assert_eq!(other.speed(), 1.5);
        assert!(!other.output_available());
    }

    #[test]
    fn full_collection_allows_replacement_only() {
        let mut prefs = Preferences::default();
        assert!(check_name(&prefs, " ").is_err());
        for i in 0..MAX_PRESETS {
            prefs.presets.insert(i.to_string(), EqPreset::default());
        }
        assert!(check_name(&prefs, "another").is_err());
        assert!(check_name(&prefs, "0").is_ok());
    }
}
