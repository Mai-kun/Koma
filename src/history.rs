//! Local session history. Callers admit only successful opens and sample the
//! active playback clock before replacing a session. No path is probed here.
use crate::{files::FileVersion, window_state::Geometry};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const CAPACITY: usize = 24;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub version: u32,
    pub window: Option<Geometry>,
    pub recent: Vec<Entry>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            window: None,
            recent: Vec::new(),
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub path: PathBuf,
    source: Option<FileVersion>,
    duration_us: u64,
    position_us: u64,
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && path
            .to_str()
            .is_some_and(|s| s.len() <= 4096 && !s.contains(char::is_control))
}

impl Entry {
    fn bookmark(&self, position_us: u64) -> Option<u64> {
        (self.source.is_some()
            && self.duration_us >= 10_000_000
            && position_us >= 2_000_000
            && self.duration_us.saturating_sub(position_us) > 3_000_000)
            .then_some(position_us)
    }
}

impl State {
    pub fn has_bookmark(&self, path: &Path) -> bool {
        self.recent
            .iter()
            .any(|e| e.path == path && e.position_us > 0)
    }

    pub fn forget_positions(&mut self) {
        for entry in &mut self.recent {
            entry.position_us = 0;
        }
    }

    pub fn validate(&mut self) {
        let mut recent = Vec::new();
        for mut entry in self.recent.drain(..) {
            if valid_path(&entry.path) && !recent.iter().any(|e: &Entry| e.path == entry.path) {
                entry.position_us = entry.bookmark(entry.position_us).unwrap_or_default();
                recent.push(entry);
                if recent.len() == CAPACITY {
                    break;
                }
            }
        }
        self.recent = recent;
    }

    pub fn opened(
        &mut self,
        path: &Path,
        version: Option<FileVersion>,
        duration_us: u64,
        resume: bool,
    ) -> Option<u64> {
        if !valid_path(path) {
            return None;
        }
        let mut entry = Entry {
            path: path.into(),
            source: version.filter(|s| s.supports_bookmark()),
            duration_us,
            position_us: 0,
        };
        let mut target = None;
        if let Some(i) = self.recent.iter().position(|old| old.path == path) {
            let old = self.recent.remove(i);
            if resume && version == old.source && duration_us == old.duration_us {
                target = entry.bookmark(old.position_us);
                entry.position_us = target.unwrap_or_default();
            }
        }
        self.recent.insert(0, entry);
        self.recent.truncate(CAPACITY);
        target
    }

    // Never recreate a removed item when the window closes.
    pub fn checkpoint(&mut self, path: &Path, position_us: u64) -> bool {
        if let Some(entry) = self.recent.iter_mut().find(|e| e.path == path) {
            let next = entry.bookmark(position_us).unwrap_or_default();
            return std::mem::replace(&mut entry.position_us, next) != next;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{StagedFile, test_dir};
    use std::fs;

    #[test]
    fn offer_uses_the_last_checkpoint_without_consuming_it_on_open() {
        let dir = test_dir();
        let path = dir.join("sample.wav");
        fs::write(&path, b"source").unwrap();
        let stamp = Some(FileVersion::read(&path).unwrap());
        let mut state = State::default();
        let duration = 180_000_000;
        state.opened(&path, stamp, duration, true);
        assert!(state.checkpoint(&path, 30_000_000));
        assert!(!state.checkpoint(&path, 30_000_000));
        let last = serde_json::to_vec(&state).unwrap();
        let mut loaded: State = serde_json::from_slice(&last).unwrap();
        loaded.validate();
        for _ in 0..2 {
            assert_eq!(
                loaded.opened(&path, stamp, duration, true),
                Some(30_000_000)
            );
        }
        assert!(loaded.checkpoint(&path, 0));
        assert_eq!(loaded.opened(&path, stamp, duration, true), None);
        loaded.checkpoint(&path, 40_000_000);
        loaded.forget_positions();
        assert_eq!(loaded.opened(&path, stamp, duration, true), None);
        loaded.recent.clear();
        assert!(!loaded.checkpoint(&path, 60_000_000));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resume_requires_same_path_identity_and_duration_after_restart() {
        let dir = test_dir();
        let path = dir.join("музыка.flac");
        fs::write(&path, b"original").unwrap();
        let stamp = FileVersion::read(&path).unwrap();
        let mut state = State::default();
        let duration = 60_000_000;
        assert_eq!(state.opened(&path, Some(stamp), duration, true), None);
        state.checkpoint(&path, 12_345_678);
        assert!(state.has_bookmark(&path));
        let bytes = serde_json::to_vec(&state).unwrap();
        let mut loaded: State = serde_json::from_slice(&bytes).unwrap();
        loaded.validate();
        assert_eq!(
            loaded.opened(&path, Some(stamp), duration, true),
            Some(12_345_678)
        );
        assert_eq!(
            loaded.opened(&dir.join("moved.flac"), Some(stamp), duration, true),
            None
        );
        assert_eq!(loaded.opened(&path, Some(stamp), duration + 1, true), None);
        assert_eq!(
            state.clone().opened(&path, Some(stamp), duration, false),
            None
        );
        assert_eq!(state.clone().opened(&path, None, duration, true), None);
        let new = StagedFile::bytes(&path, b"replaced")
            .unwrap()
            .replace(&path, stamp)
            .unwrap();
        assert_eq!(state.opened(&path, Some(new), duration, true), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn short_tracks_start_end_and_clear_discard_old_positions() {
        let dir = test_dir();
        let path = dir.join("sound.wav");
        fs::write(&path, b"test").unwrap();
        let version = Some(FileVersion::read(&path).unwrap());
        let mut state = State::default();
        for (duration, pos) in [
            (0, 3_000_000),
            (9_999_999, 4_000_000),
            (12_000_000, 1_999_999),
            (12_000_000, 9_000_000),
            (12_000_000, 12_000_000),
            (12_000_000, u64::MAX),
        ] {
            state.opened(&path, version, duration, true);
            state.checkpoint(&path, 5_000_000);
            state.checkpoint(&path, pos);
            assert_eq!(state.opened(&path, version, duration, true), None);
        }
        state.recent.clear();
        state.checkpoint(&path, 4_000_000);
        assert!(state.recent.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn history_is_bounded_and_validation_never_needs_existing_files() {
        let dir = test_dir();
        let mut state = State::default();
        for i in 0..50 {
            state.opened(&dir.join(format!("{i}.png")), None, 0, false);
        }
        assert_eq!(state.recent.len(), CAPACITY);
        let head = dir.join("42.png");
        state.opened(&head, None, 0, false);
        assert_eq!(state.recent[0].path, head);
        assert_eq!(state.recent[1].path, dir.join("49.png"));
        let mut loaded = state.clone();
        loaded.recent.insert(0, Entry::default());
        loaded.recent.insert(1, state.recent[0].clone());
        loaded.recent.extend(state.recent.clone());
        loaded.validate();
        assert!(state == loaded);
        fs::remove_dir_all(dir).unwrap();
    }
}
