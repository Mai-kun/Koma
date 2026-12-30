//! Bounded JSON documents with independent conflict detection. Never lock
//! the replaceable document itself. A stable sibling lock coordinates writers
//! while FileVersion catches changes since this instance loaded the document.

use crate::files::{FileVersion, StagedFile};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const LIMIT: usize = 256 * 1024;

fn location(state: bool) -> Result<PathBuf> {
    let filename = if state {
        "state.json"
    } else {
        "preferences.json"
    };
    if let Some(home) = std::env::var_os("KOMA_HOME") {
        let home = PathBuf::from(home);
        ensure!(home.is_absolute(), "KOMA_HOME должен быть абсолютным путём");
        return Ok(home.join(filename));
    }
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    let root = absolute(if state { "LOCALAPPDATA" } else { "APPDATA" })
        .context("Не найден каталог данных приложения")?
        .join("Koma");
    #[cfg(not(windows))]
    let root = {
        let (key, fallback) = if state {
            ("XDG_STATE_HOME", ".local/state")
        } else {
            ("XDG_CONFIG_HOME", ".config")
        };
        absolute(key)
            .or_else(|| absolute("HOME").map(|home| home.join(fallback)))
            .context("Не найден домашний каталог")?
            .join("koma")
    };
    Ok(root.join(filename))
}

#[derive(Deserialize)]
struct Header {
    #[serde(default)]
    version: u32,
}

fn read<T: DeserializeOwned + Default>(
    path: &Path,
    limit: usize,
) -> Result<(Option<FileVersion>, T)> {
    let stamp = match FileVersion::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((None, T::default())),
        result => result?,
    };
    let mut bytes = Vec::new();
    File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "Файл настроек слишком большой");
    stamp.verify(path)?;
    // Deserialize the header as a struct to reject duplicate version keys.
    // An array is also a valid struct representation in Serde. Reject it here.
    ensure!(
        bytes.iter().find(|c| !c.is_ascii_whitespace()) == Some(&b'{'),
        "Ожидается объект JSON"
    );
    let header: Header = serde_json::from_slice(&bytes)?;
    ensure!(header.version <= 1, "Требуется более новая версия Koma");
    let mut value: T = serde_json::from_slice(&bytes)?;
    if header.version == 0 {
        // The unversioned draft used the same field names. Upgrade in
        // memory only. Leave the file untouched until a real change.
        let mut doc: serde_json::Value = serde_json::from_slice(&bytes)?;
        doc["version"] = 1.into();
        value = serde_json::from_value(doc)?;
    }
    Ok((Some(stamp), value))
}

pub struct Store<T> {
    limit: usize,
    path: Option<PathBuf>,
    stamp: Option<FileVersion>,
    last: Option<T>,
}

impl<T: Default + Clone + PartialEq + Serialize + DeserializeOwned> Store<T> {
    pub fn load(state: bool) -> (Self, T, Option<String>) {
        let name = if state {
            "state.json"
        } else {
            "preferences.json"
        };
        Self::open(location(state), name)
    }

    fn open(path: Result<PathBuf>, name: &str) -> (Self, T, Option<String>) {
        Self::open_bounded(path, name, LIMIT)
    }

    pub(crate) fn color_presets() -> (Self, T, Option<String>) {
        let name = "color-presets.json";
        Self::open(location(false).map(|p| p.with_file_name(name)), name)
    }

    pub(crate) fn playlists() -> (Self, T, Option<String>) {
        let name = "playlists.json";
        Self::open_bounded(
            location(true).map(|p| p.with_file_name(name)),
            name,
            2 * 1024 * 1024,
        )
    }

    pub(crate) fn media_lists() -> (Self, T, Option<String>) {
        let name = "media-lists.json";
        Self::open_bounded(
            location(true).map(|p| p.with_file_name(name)),
            name,
            2 * 1024 * 1024,
        )
    }

    fn open_bounded(path: Result<PathBuf>, name: &str, limit: usize) -> (Self, T, Option<String>) {
        match path
            .and_then(|path| read::<T>(&path, limit).map(|(stamp, value)| (path, stamp, value)))
        {
            Ok((path, stamp, value)) => (
                Self {
                    limit,
                    path: Some(path),
                    stamp,
                    last: Some(value.clone()),
                },
                value,
                None,
            ),
            Err(error) => {
                tracing::warn!(%name, %error, "Ошибка чтения настроек");
                let message = format!(
                    "Проверьте {name} и перезапустите Koma. Сохранение этого файла отключено."
                );
                (
                    Self {
                        limit,
                        path: None,
                        stamp: None,
                        last: None,
                    },
                    T::default(),
                    Some(message),
                )
            }
        }
    }

    pub fn save(&mut self, value: &T) -> Result<()> {
        let path = self
            .path
            .as_deref()
            .context("Исходный файл не прочитан. Сохранение отключено")?;
        if self.last.as_ref() == Some(value) {
            return Ok(());
        }
        let parent = path.parent().context("Не найден каталог настроек")?;
        let bytes = serde_json::to_vec_pretty(value)?;
        ensure!(bytes.len() <= self.limit, "Превышен размер файла настроек");
        ensure!(
            serde_json::from_slice::<Header>(&bytes)?.version == 1,
            "Неизвестная версия настроек"
        );
        fs::create_dir_all(parent)?;
        let mut stage = StagedFile::bytes(path, &bytes)?;
        // Keep the lock file even after releasing the handle. Removing it
        // could create two different lock objects with the same pathname.
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.try_lock()
            .context("Другой экземпляр Koma сохраняет изменения")?;
        self.stamp = Some(match self.stamp {
            Some(stamp) => stage.replace(path, stamp)?,
            None => {
                stage.publish_new(path)?;
                FileVersion::read(path)?
            }
        });
        self.last = Some(value.clone());
        Ok(())
    }
}

#[cfg(any(windows, test))]
impl Store<crate::preferences::Preferences> {
    /// An unchanged snapshot can become stale while a second instance opts out.
    pub fn current_for_install(&self) -> bool {
        matches!((&self.path, self.stamp), (Some(path), Some(stamp))
            if FileVersion::read(path).is_ok_and(|actual| actual == stamp))
    }

    /// Apply installation defaults only to an absent, writable preferences document.
    /// Keep a first explicit opt-out even if it equals the legacy default.
    pub fn first_install(
        &mut self,
        prefs: &mut crate::preferences::Preferences,
        prerelease: &str,
        installed: impl FnOnce() -> bool,
    ) {
        if self.path.is_some() && self.stamp.is_none() && installed() {
            prefs.update_policy = 3;
            prefs.update_preview = !prerelease.is_empty();
            self.last = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{files::test_dir, preferences::Preferences};

    fn open(path: &Path) -> (Store<Preferences>, Preferences, Option<String>) {
        Store::open(Ok(path.to_owned()), "preferences.json")
    }

    #[test]
    fn mixed_store_preserves_audio_document_and_detects_conflicts() {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        struct ListDoc {
            version: u32,
            names: Vec<String>,
        }
        impl Default for ListDoc {
            fn default() -> Self {
                Self {
                    version: 1,
                    names: Vec::new(),
                }
            }
        }
        let dir = test_dir();
        let audio = dir.join("playlists.json");
        let mixed = dir.join("media-lists.json");
        let legacy = br#"{"version":1,"next_id":2,"active":1,"lists":[{"id":1,"name":"Audio","tracks":[]}]}"#;
        fs::write(&audio, legacy).unwrap();
        let open_mixed = || {
            Store::<ListDoc>::open_bounded(Ok(mixed.clone()), "media-lists.json", 2 * 1024 * 1024)
        };
        let (mut store, mut doc, error) = open_mixed();
        assert!(error.is_none());
        store.save(&doc).unwrap();
        assert!(!mixed.exists());
        doc.names.push("Mixed".into());
        store.save(&doc).unwrap();
        let (mut concurrent, mut other, _) = open_mixed();
        other.names.push("Concurrent".into());
        concurrent.save(&other).unwrap();
        doc.names.push("Stale".into());
        assert!(store.save(&doc).is_err());
        assert_eq!(open_mixed().1, other);
        assert_eq!(fs::read(&audio).unwrap().as_slice(), legacy.as_slice());
        let draft = r#"{"version":0,"names":["Draft"]}"#;
        fs::write(&mixed, draft).unwrap();
        let (mut store, migrated, error) = open_mixed();
        assert!(error.is_none());
        assert_eq!(migrated.version, 1);
        store.save(&migrated).unwrap();
        assert_eq!(fs::read_to_string(&mixed).unwrap(), draft);
        for invalid in [r#"{"version":2,"names":[]}"#, "{broken"] {
            fs::write(&mixed, invalid).unwrap();
            let (mut store, _, error) = open_mixed();
            assert!(error.is_some());
            assert!(store.save(&doc).is_err());
            assert_eq!(fs::read_to_string(&mixed).unwrap(), invalid);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn installed_update_defaults_preserve_manual_choices_and_unreadable_profiles() {
        let dir = test_dir();
        let path = dir.join("preferences.json");
        let (mut store, mut p, _) = open(&path);
        store.first_install(&mut p, "rc.1", || false);
        assert_eq!(p.update_policy, 0);
        store.first_install(&mut p, "rc.1", || true);
        assert_eq!(p.update_policy, 3);
        assert!(p.update_preview);
        store.save(&p).unwrap();
        assert!(store.current_for_install());
        let (mut second, _, _) = open(&path);
        second.save(&Preferences::default()).unwrap();
        store.save(&p).unwrap();
        assert!(!store.current_for_install());
        let (mut store, mut p, _) = open(&path);
        store.first_install(&mut p, "rc.2", || panic!("existing profile"));
        assert_eq!(p, Preferences::default());
        fs::write(&path, r#"{"version":2}"#).unwrap();
        let (mut store, mut p, error) = open(&path);
        assert!(error.is_some());
        store.first_install(&mut p, "", || panic!("unreadable profile"));
        assert_eq!(p.update_policy, 0);
        let (mut store, mut p, _) = open(&dir.join("stable.json"));
        store.first_install(&mut p, "", || true);
        assert_eq!(p.update_policy, 3);
        assert!(!p.update_preview);
        store.save(&Preferences::default()).unwrap();
        let (mut store, mut p, _) = open(&dir.join("stable.json"));
        store.first_install(&mut p, "", || panic!("explicit first-run opt-out"));
        assert_eq!(p.update_policy, 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_run_and_unchanged_values_do_not_write() {
        let dir = test_dir();
        let path = dir.join("профиль/preferences.json");
        let (mut store, mut prefs, error) = open(&path);
        assert!(error.is_none());
        store.save(&prefs).unwrap();
        assert!(!path.parent().unwrap().exists());
        prefs.history = true;
        store.save(&prefs).unwrap();
        let saved = FileVersion::read(&path).unwrap();
        store.save(&prefs).unwrap();
        saved.verify(&path).unwrap();
        assert_eq!(open(&path).1, prefs);
        store.save(&Preferences::default()).unwrap();
        assert_eq!(open(&path).1, Preferences::default());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_requires_a_real_edit_and_survives_failed_publication() {
        let dir = test_dir();
        let path = dir.join("preferences.json");
        for draft in [r#"{"speed":2}"#, r#"{"version":0,"speed":2}"#] {
            fs::write(&path, draft).unwrap();
            let (mut store, mut prefs, error) = open(&path);
            assert!(error.is_none());
            assert_eq!(prefs.version, 1);
            assert_eq!(prefs.speed, 2.0);
            store.save(&prefs).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), draft);
            prefs.history = true;
            let original = fs::metadata(&path).unwrap().permissions();
            let mut denied = original.clone();
            denied.set_readonly(true);
            fs::set_permissions(&path, denied).unwrap();
            let result = store.save(&prefs);
            fs::set_permissions(&path, original).unwrap();
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), draft);
            store.save(&prefs).unwrap();
            assert_eq!(
                serde_json::from_slice::<Header>(&fs::read(&path).unwrap())
                    .unwrap()
                    .version,
                1
            );
            assert_eq!(open(&path).1, prefs);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_oversized_and_future_documents_remain_read_only() {
        let dir = test_dir();
        let path = dir.join("preferences.json");
        let oversized = " ".repeat(LIMIT + 1);
        for invalid in [
            r#"{"version":"#,
            "[]",
            r#"{"version":2}"#,
            r#"{"version":2,"version":1}"#,
            r#"{"speed":"x"}"#,
            &oversized,
        ] {
            fs::write(&path, invalid).unwrap();
            let (mut store, mut prefs, error) = open(&path);
            assert!(error.is_some());
            assert_eq!(prefs, Preferences::default());
            assert!(store.save(&prefs).is_err());
            prefs.volume = 0.3;
            assert!(store.save(&prefs).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_stage_is_never_read_as_a_committed_document() {
        let dir = test_dir();
        let path = dir.join("preferences.json");
        let (mut writer, mut prefs, _) = open(&path);
        prefs.history = true;
        writer.save(&prefs).unwrap();
        let stage = StagedFile::bytes(&path, br#"{"version":1,"history":false}"#).unwrap();
        assert_eq!(open(&path).1, prefs);
        drop(stage);
        assert_eq!(open(&path).1, prefs);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contending_and_stale_instances_cannot_overwrite_committed_data() {
        let dir = test_dir();
        let path = dir.join("preferences.json");
        let (mut writer, mut prefs, _) = open(&path);
        let (mut rival, _, _) = open(&path);
        prefs.volume = 0.25;
        writer.save(&prefs).unwrap();
        assert!(rival.save(&prefs).is_err());
        let (mut rival, mut next, _) = open(&path);
        next.volume = 0.75;
        let lock = File::options()
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(rival.save(&next).is_err());
        drop(lock);
        assert_eq!(open(&path).1, prefs);
        prefs.volume = 0.5;
        writer.save(&prefs).unwrap();
        assert!(rival.save(&next).is_err());
        assert_eq!(open(&path).1, prefs);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
