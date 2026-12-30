//! Durable choices only. Playback clocks, edit state, native handles and
//! diagnostic overrides belong to their respective runtime owners.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const MAX_PRESETS: usize = 32;
pub const MAX_SHADERS: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqPreset {
    pub bands: [f32; 10],
    pub preamp: f32,
}

/// Optional toolbar groups only. Essential actions are never configurable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolbarPreferences {
    pub image_edit_tools: bool,
    pub image_filmstrip: bool,
    pub video_steps: bool,
    pub video_picture_tools: bool,
    pub video_snapshot: bool,
    pub audio_sound_tools: bool,
    pub audio_metadata_tools: bool,
    pub audio_list: bool,
}
impl Default for ToolbarPreferences {
    fn default() -> Self {
        Self {
            image_edit_tools: true,
            image_filmstrip: true,
            video_steps: true,
            video_picture_tools: true,
            video_snapshot: true,
            audio_sound_tools: true,
            audio_metadata_tools: true,
            audio_list: true,
        }
    }
}
impl ToolbarPreferences {
    pub fn set_group(&mut self, group: &str, visible: bool) -> bool {
        let flag = match group {
            "image-edit-tools" => &mut self.image_edit_tools,
            "image-filmstrip" => &mut self.image_filmstrip,
            "video-steps" => &mut self.video_steps,
            "video-picture-tools" => &mut self.video_picture_tools,
            "video-snapshot" => &mut self.video_snapshot,
            "audio-sound-tools" => &mut self.audio_sound_tools,
            "audio-metadata-tools" => &mut self.audio_metadata_tools,
            "audio-list" => &mut self.audio_list,
            _ => return false,
        };
        *flag = visible;
        true
    }
    pub fn reset_mode(&mut self, mode: &str) -> bool {
        match mode {
            "image" => {
                self.image_edit_tools = true;
                self.image_filmstrip = true;
            }
            "video" => {
                self.video_steps = true;
                self.video_picture_tools = true;
                self.video_snapshot = true;
            }
            "audio" => {
                self.audio_sound_tools = true;
                self.audio_metadata_tools = true;
                self.audio_list = true;
            }
            _ => return false,
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub version: u32,
    pub update_policy: u8,
    pub update_preview: bool,
    pub update_weekly: bool,
    pub last_update: u64,
    pub ui_scale: u8,
    pub toolbar: ToolbarPreferences,
    pub overlay: bool,
    pub frameless: bool,
    pub remember_window: bool,
    pub history: bool,
    pub resume: bool,
    /// Modifier of the original resume flag. Older automatic profiles stay automatic.
    pub offer_resume: bool,
    pub shortcuts: BTreeMap<String, String>,

    pub background: u8,
    pub bg_color: String,
    pub slideshow: u8,
    pub filmstrip: bool,

    pub volume: f32,
    pub fixed_opening_volume: bool,
    pub opening_volume: f32,
    pub output: Option<String>,
    pub repeat: u8,
    pub shuffle: bool,
    pub speed: f32,
    pub eq_enabled: bool,
    pub bands: [f32; 10],
    pub preamp: f32,
    pub presets: BTreeMap<String, EqPreset>,

    pub quality: u8,
    pub deband: bool,
    pub dither: bool,
    pub hwaccel: bool,
    pub sub_mode: u8,
    pub shaders: Vec<PathBuf>,
    pub icc: Option<PathBuf>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: 1,
            update_policy: 0,
            update_preview: false,
            update_weekly: false,
            last_update: 0,
            ui_scale: 0,
            toolbar: ToolbarPreferences::default(),
            overlay: true,
            frameless: false,
            remember_window: true,
            history: false,
            resume: false,
            offer_resume: false,
            shortcuts: BTreeMap::new(),
            background: 0,
            bg_color: "#12121a".into(),
            slideshow: 1,
            filmstrip: false,
            volume: 1.0,
            fixed_opening_volume: false,
            opening_volume: 0.5,
            output: None,
            repeat: 0,
            shuffle: false,
            speed: 1.0,
            eq_enabled: true,
            bands: [0.0; 10],
            preamp: 0.0,
            presets: BTreeMap::new(),
            quality: 1,
            deband: true,
            dither: true,
            hwaccel: true,
            sub_mode: 0,
            shaders: Vec::new(),
            icc: None,
        }
    }
}

fn finite(value: f32, low: f32, high: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(low, high)
    } else {
        fallback
    }
}

fn validate_eq(preamp: &mut f32, bands: &mut [f32; 10]) {
    for db in std::iter::once(preamp).chain(bands) {
        *db = finite(*db, -12.0, 12.0, 0.0);
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 64
        && !name.contains(char::is_control)
}

// Keep validation independent of the filesystem, CPAL and graphics drivers.
fn valid_resource(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && path
            .to_str()
            .is_some_and(|s| s.len() <= 4096 && !s.contains(char::is_control))
}

impl Preferences {
    pub fn resume_mode(&self) -> i32 {
        match (self.history && self.resume, self.offer_resume) {
            (false, _) => 0,
            (true, true) => 1,
            (true, false) => 2,
        }
    }

    pub fn set_resume_mode(&mut self, mode: i32) {
        self.resume = self.history && matches!(mode, 1 | 2);
        self.offer_resume = self.resume && mode == 1;
    }

    pub fn opening_level(&self) -> Option<f32> {
        self.fixed_opening_volume.then_some(self.opening_volume)
    }

    // Keep the old Preview choice in the profile for rollback, but a regular
    // release must never install a later test build, even after an RC upgrade.
    #[cfg(any(windows, test))]
    pub fn update_channel(&self, prerelease: &str) -> &'static str {
        if self.update_preview && !prerelease.is_empty() {
            "preview"
        } else {
            "stable"
        }
    }

    pub fn apply_video(&self) {
        use crate::settings::{self, Quality, SubMode};
        let hot = settings::global();
        hot.set_hwaccel(self.hwaccel && std::env::var_os("KOMA_DECODER_SW").is_none());
        hot.set_quality(Quality::from_u8(self.quality));
        hot.set_deband(self.deband);
        hot.set_dither(self.dither);
        hot.set_sub_mode(SubMode::from_u8(self.sub_mode));
    }

    /// Validate supported versions only. The storage layer handles version
    /// migration and read-only recovery before applying these bounds.
    pub fn validate(&mut self) {
        let defaults = Self::default();
        self.set_resume_mode(self.resume_mode());
        for (index, max, fallback) in [
            (&mut self.ui_scale, 3, defaults.ui_scale),
            (&mut self.update_policy, 3, 0),
            (&mut self.quality, 2, defaults.quality),
            (&mut self.sub_mode, 3, defaults.sub_mode),
            (&mut self.background, 3, defaults.background),
            (&mut self.slideshow, 3, defaults.slideshow),
            (&mut self.repeat, 2, defaults.repeat),
        ] {
            if *index > max {
                *index = fallback;
            }
        }
        let hex = self.bg_color.strip_prefix('#').unwrap_or(&self.bg_color);
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            self.bg_color = defaults.bg_color;
        } else if !self.bg_color.starts_with('#') {
            self.bg_color.insert(0, '#');
        }
        self.volume = finite(self.volume, 0.0, 1.0, defaults.volume);
        self.opening_volume = finite(self.opening_volume, 0.0, 1.0, defaults.opening_volume);
        self.speed = finite(self.speed, 0.25, 4.0, defaults.speed);
        validate_eq(&mut self.preamp, &mut self.bands);
        if self.output.as_ref().is_some_and(|id| {
            id.trim().is_empty() || id.len() > 1024 || id.contains(char::is_control)
        }) {
            self.output = None;
        }
        self.shaders.retain(|p| valid_resource(p));
        self.shaders.truncate(MAX_SHADERS);
        if self.icc.as_deref().is_some_and(|p| !valid_resource(p)) {
            self.icc = None;
        }
        self.presets.retain(|name, preset| {
            validate_eq(&mut preset.preamp, &mut preset.bands);
            valid_name(name)
        });
        while self.presets.len() > MAX_PRESETS {
            self.presets.pop_last();
        }
        // An empty binding explicitly unassigns an action. Action-specific
        // syntax and conflicts require knowledge of the dispatcher's scopes.
        self.shortcuts.retain(|id, binding| {
            valid_name(id) && binding.len() <= 64 && !binding.contains(char::is_control)
        });
        while self.shortcuts.len() > 128 {
            self.shortcuts.pop_last();
        }
    }
}

#[test]
fn existing_profiles_never_opt_into_installation() {
    for data in [r#"{"version":1}"#, r#"{"version":1,"update_policy":99}"#] {
        let mut p: Preferences = serde_json::from_str(data).unwrap();
        p.validate();
        assert_eq!(p.update_policy, 0);
        assert!(!p.update_preview);
        p.update_policy = 2;
        p.update_weekly = true;
        assert_eq!(
            p,
            serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap()
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn toolbar_choices_migrate_and_reset_only_the_selected_mode() {
        let mut prefs: Preferences =
            serde_json::from_str(r#"{"ui_scale":2,"toolbar":{"image_filmstrip":false}}"#).unwrap();
        assert_eq!(prefs.ui_scale, 2);
        assert!(prefs.toolbar.image_edit_tools);
        assert!(!prefs.toolbar.image_filmstrip);
        assert!(prefs.toolbar.set_group("video-steps", false));
        assert!(prefs.toolbar.set_group("audio-list", false));
        assert!(!prefs.toolbar.set_group("video-export", false));
        assert!(!prefs.toolbar.reset_mode("unknown"));
        assert!(prefs.toolbar.reset_mode("image"));
        assert_eq!(prefs.ui_scale, 2);
        assert!(prefs.toolbar.image_filmstrip);
        assert!(!prefs.toolbar.video_steps);
        assert!(!prefs.toolbar.audio_list);
        prefs.validate();
        let json = serde_json::to_string(&prefs).unwrap();
        assert_eq!(serde_json::from_str::<Preferences>(&json).unwrap(), prefs);
        assert!(serde_json::from_str::<Preferences>(r#"{"toolbar":{"video_steps":42}}"#).is_err());
    }

    #[test]
    fn resume_modes_preserve_legacy_automatic_and_respect_private_profiles() {
        for (data, expected) in [
            (r#"{"version":1}"#, 0),
            (r#"{"history":true,"resume":false}"#, 0),
            (r#"{"history":true,"resume":true}"#, 2),
            (r#"{"history":true,"resume":true,"offer_resume":true}"#, 1),
            (r#"{"history":false,"resume":true,"offer_resume":true}"#, 0),
        ] {
            let mut p: Preferences = serde_json::from_str(data).unwrap();
            p.validate();
            assert_eq!(p.resume_mode(), expected);
            assert_eq!(p.resume, expected > 0);
            assert_eq!(p.offer_resume, expected == 1);
            for mode in [0, 1, 2, 9] {
                p.set_resume_mode(mode);
                let mut saved: Preferences =
                    serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
                saved.validate();
                assert_eq!(
                    saved.resume_mode(),
                    if p.history && mode <= 2 { mode } else { 0 }
                );
            }
        }
    }

    #[test]
    fn opening_level_is_opt_in_validated_and_independent_of_manual_volume() {
        let mut p: Preferences = serde_json::from_str(r#"{"version":1,"volume":0.22}"#).unwrap();
        p.validate();
        assert_eq!(
            (p.opening_level(), p.opening_volume, p.volume),
            (None, 0.5, 0.22)
        );
        p.fixed_opening_volume = true;
        p.volume = 0.77;
        for (stored, expected) in [(-0.2, 0.0), (0.5, 0.5), (1.2, 1.0), (f32::NAN, 0.5)] {
            p.opening_volume = stored;
            p.validate();
            let saved: Preferences =
                serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
            assert_eq!(saved.opening_level(), Some(expected));
            assert_eq!(saved.volume, 0.77);
        }
    }

    #[test]
    fn scale_defaults_and_roundtrips_without_resetting_update_policy() {
        for extra in ["", ",\"ui_scale\":99", ",\"ui_scale\":0"] {
            let input = format!("{{\"version\":1,\"update_policy\":1{extra}}}");
            let mut p: super::Preferences = serde_json::from_str(&input).unwrap();
            p.validate();
            assert_eq!(p.ui_scale, 0);
            for index in 0..=3 {
                p.ui_scale = index;
                let mut saved: super::Preferences =
                    serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
                saved.validate();
                assert_eq!((saved.ui_scale, saved.update_policy), (index, 1));
            }
        }
    }

    use super::*;

    #[test]
    fn numeric_releases_keep_rc_preferences_but_ignore_preview() {
        for policy in 0..=3 {
            let mut prefs: Preferences = serde_json::from_value(serde_json::json!({
                "version": 1, "update_preview": true, "update_policy": policy,
                "update_weekly": true, "last_update": 1_798_000_000_u64
            }))
            .unwrap();
            prefs.validate();
            assert_eq!(prefs.update_channel("rc.2"), "preview");
            assert_eq!(prefs.update_channel(""), "stable");
            let saved = serde_json::to_string(&prefs).unwrap();
            let restored: Preferences = serde_json::from_str(&saved).unwrap();
            assert!(restored.update_preview && restored.update_weekly);
            assert_eq!(restored.update_policy, policy);
            assert_eq!(restored.last_update, 1_798_000_000);
            assert_eq!(restored.update_channel(""), "stable");
        }
        assert_eq!(Preferences::default().update_channel("rc.2"), "stable");
    }

    #[test]
    fn defaults_and_explicit_unassignments_survive_round_trip() {
        let mut prefs: Preferences =
            serde_json::from_str(r#"{"shortcuts":{"future.action":"F8","open":""},"unknown":7}"#)
                .unwrap();
        prefs.validate();
        assert_eq!(
            prefs,
            Preferences {
                shortcuts: BTreeMap::from([
                    ("future.action".into(), "F8".into()),
                    ("open".into(), String::new()),
                ]),
                ..Preferences::default()
            }
        );
        let json = serde_json::to_string(&prefs).unwrap();
        assert_eq!(serde_json::from_str::<Preferences>(&json).unwrap(), prefs);
    }

    #[test]
    fn invalid_numeric_values_cannot_reach_the_dsp() {
        for json in [
            r#"{"speed":1e999}"#,
            r#"{"volume":NaN}"#,
            r#"{"quality":300}"#,
        ] {
            assert!(serde_json::from_str::<Preferences>(json).is_err());
        }
        let mut prefs = Preferences {
            volume: f32::NAN,
            speed: f32::INFINITY,
            bands: [f32::NEG_INFINITY; 10],
            preamp: -20.0,
            quality: 4,
            sub_mode: 255,
            background: 8,
            slideshow: 4,
            repeat: 3,
            bg_color: "#12éffa".into(),
            output: Some("bad\0id".into()),
            ..Preferences::default()
        };
        prefs.validate();
        assert_eq!(
            prefs,
            Preferences {
                preamp: -12.0,
                ..Preferences::default()
            }
        );
    }

    #[test]
    fn collections_are_bounded_and_paths_do_not_depend_on_the_working_directory() {
        let shader = std::env::temp_dir().join("shader.glsl");
        let mut prefs = Preferences {
            output: Some("device#1".into()),
            bg_color: "ffaAbb".into(),
            shaders: vec![shader.clone(); MAX_SHADERS + 1],
            icc: Some("profile.icc".into()),
            shortcuts: (0..160).map(|i| (i.to_string(), "F6".into())).collect(),
            presets: (0..40)
                .map(|i| {
                    (
                        format!("Музыка {i}"),
                        EqPreset {
                            preamp: 20.0,
                            bands: [-14.0; 10],
                        },
                    )
                })
                .collect(),
            ..Preferences::default()
        };
        prefs.shaders.insert(0, "relative.glsl".into());
        prefs.presets.insert(" ".into(), EqPreset::default());
        prefs.validate();
        assert_eq!(prefs.shaders, vec![shader; MAX_SHADERS]);
        assert!(prefs.icc.is_none());
        assert_eq!(prefs.bg_color, "#ffaAbb");
        assert_eq!(prefs.output.as_deref(), Some("device#1"));
        assert_eq!(prefs.shortcuts.len(), 128);
        assert_eq!(prefs.presets.len(), MAX_PRESETS);
        assert!(
            prefs
                .presets
                .values()
                .all(|p| p.preamp == 12.0 && p.bands == [-12.0; 10])
        );
        let once = prefs.clone();
        prefs.validate();
        assert_eq!(once, prefs);
    }
}
