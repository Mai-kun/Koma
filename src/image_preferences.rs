//! Image viewing choices survive navigation. Edits and gallery jobs stay local.
use crate::{
    MainWindow, Options, apply_bg_custom, image_editor::ImageEditor, profile::Profile,
    sync_bg_picker,
};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;

pub fn project(ui: &MainWindow, profile: &Profile) {
    let prefs = profile.read();
    let options = ui.global::<Options>();
    options.set_background(prefs.background.into());
    options.set_slideshow(prefs.slideshow.into());
    options.set_filmstrip(prefs.filmstrip);
}

pub fn restore(ui: &MainWindow, profile: &Profile, editor: &Rc<RefCell<ImageEditor>>) {
    let prefs = profile.read();
    if let Some((r, g, b)) = crate::image_editor::parse_hex_color(&prefs.bg_color) {
        let [r, g, b] = [r, g, b].map(|v| (v * 255.0).round() as u8);
        sync_bg_picker(ui, r, g, b);
    }
    editor
        .borrow_mut()
        .set_bg_mode(prefs.background.into(), &prefs.bg_color);
    ui.set_bg_mode_index(prefs.background.into());
    ui.set_slideshow_interval(prefs.slideshow.into());
    ui.set_filmstrip_open(prefs.filmstrip);
    project(ui, profile);
}

pub fn install(ui: &MainWindow, profile: &Rc<Profile>, editor: &Rc<RefCell<ImageEditor>>) {
    let weak = ui.as_weak();
    let picker = editor.clone();
    let profile = profile.clone();
    ui.on_bg_mode_changed(move |index, hex| {
        let Some(ui) = weak.upgrade() else { return };
        if index == 3 {
            if crate::image_editor::parse_hex_color(hex.as_str()).is_none() {
                ui.set_status_text("Введите цвет в формате #RRGGBB".into());
                return;
            }
            apply_bg_custom(&ui, &picker, hex.as_str());
        } else {
            picker.borrow_mut().set_bg_mode(index, hex.as_str());
        }
        let editor = picker.borrow();
        let mode = editor.bg_mode_index();
        ui.set_bg_mode_index(mode);
        profile.change(|prefs| {
            prefs.background = mode as u8;
            if let Some((r, g, b)) = editor.bg_custom_rgb() {
                prefs.bg_color = format!("#{r:02X}{g:02X}{b:02X}");
            }
        });
        project(&ui, &profile);
    });

    let weak = ui.as_weak();
    ui.on_bg_color_input(move |hex| {
        if let Some(ui) = weak.upgrade() {
            ui.invoke_bg_mode_changed(3, hex);
        }
    });
    let weak = ui.as_weak();
    ui.on_bg_slider_changed(move |channel, value| {
        let Some(ui) = weak.upgrade() else { return };
        let mut rgb = [ui.get_bg_r(), ui.get_bg_g(), ui.get_bg_b()];
        let Some(component) = rgb.get_mut(channel as usize) else {
            return;
        };
        *component = (value.clamp(0.0, 1.0) * 255.0).round() as i32;
        let [r, g, b] = rgb;
        ui.invoke_bg_mode_changed(3, format!("#{r:02X}{g:02X}{b:02X}").into());
    });
    let editor = editor.clone();
    let weak = ui.as_weak();
    ui.on_bg_toggle_requested(move || {
        let Some(ui) = weak.upgrade() else { return };
        let open = !ui.get_bg_open();
        ui.set_bg_open(open);
        if open {
            let editor = editor.borrow();
            ui.set_bg_mode_index(editor.bg_mode_index());
            if let Some((r, g, b)) = editor.bg_custom_rgb() {
                sync_bg_picker(&ui, r, g, b);
            }
        }
    });
}
