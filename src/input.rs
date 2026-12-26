//! Connect keyboard dispatch and settings to the same validated assignments.
use super::{MainWindow, Options, Shortcuts, profile::Profile, shortcuts};
use slint::{ComponentHandle, SharedString};
use std::cell::Cell;
use std::rc::Rc;

pub fn refresh(ui: &MainWindow, profile: &Profile) {
    let keys = ui.global::<Shortcuts>();
    keys.set_recording(false);
    keys.set_revision(keys.get_revision().wrapping_add(1));
    let prefs = profile.read();
    let rows = shortcuts::ACTIONS
        .iter()
        .map(|action| {
            let binding = shortcuts::label(&prefs.shortcuts, action.id);
            SharedString::from(format!(
                "{}    {}",
                action.name,
                if binding.is_empty() { "—" } else { &binding }
            ))
        })
        .collect::<Vec<_>>();
    ui.global::<Options>()
        .set_actions(Rc::new(slint::VecModel::from(rows)).into());
}

fn update(ui: &MainWindow, profile: &Rc<Profile>, index: i32, key: Option<&str>) {
    let Some(action) = shortcuts::ACTIONS.get(index as usize) else {
        return;
    };
    let mut map = profile.read().shortcuts.clone();
    let result = shortcuts::assign(&mut map, action.id, key);
    ui.global::<Shortcuts>().set_recording(false);
    let options = ui.global::<Options>();
    if let Err(message) = result {
        options.set_notice(message.into());
    } else {
        profile.change(|prefs| prefs.shortcuts = map);
        options.set_notice(Default::default());
        refresh(ui, profile);
    }
}

pub fn install(ui: &MainWindow, profile: &Rc<Profile>) {
    let keys = ui.global::<Shortcuts>();
    let labels = profile.clone();
    keys.on_label(move |id, _| shortcuts::label(&labels.read().shortcuts, id.as_str()).into());
    let dispatch = profile.clone();
    keys.on_resolve(move |text, ctrl, shift, alt, repeat, mode| {
        shortcuts::resolve(
            &dispatch.read().shortcuts,
            text.as_str(),
            ctrl,
            shift,
            alt,
            repeat,
            mode,
        )
        .into()
    });
    let pending = Rc::new(Cell::new(-1));
    let edit = profile.clone();
    let weak = ui.as_weak();
    let selected = pending.clone();
    ui.global::<Options>().on_shortcut(move |index, op| {
        let Some(ui) = weak.upgrade() else { return };
        match op {
            0 => {
                selected.set(index);
                ui.global::<Options>()
                    .set_notice("Нажмите клавиши · Esc — отмена".into());
                ui.global::<Shortcuts>().set_recording(true);
            }
            1 => update(&ui, &edit, index, Some("")),
            2 => update(&ui, &edit, index, None),
            3 => {
                edit.change(|prefs| prefs.shortcuts.clear());
                refresh(&ui, &edit);
            }
            _ => {}
        }
    });
    let weak = ui.as_weak();
    let edit = profile.clone();
    keys.on_capture(move |text, ctrl, shift, alt| {
        let Some(ui) = weak.upgrade() else { return };
        if text.is_empty() {
            ui.global::<Shortcuts>().set_recording(false);
            ui.global::<Options>().set_notice(Default::default());
        } else if let Some(chord) = shortcuts::capture(text.as_str(), ctrl, shift, alt) {
            update(&ui, &edit, pending.get(), Some(&chord));
        }
    });
    refresh(ui, profile);
}
