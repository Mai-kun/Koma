//! Редактор тегов аудиофайлов на чистом Rust (lofty).
//!
//! Читает и записывает метаданные (Title, Artist, Album, Album Artist, Year,
//! Track Number, Disc Number, Genre, Comment) напрямую в файл без перекодирования аудиопотока и без FFmpeg.

use crate::files::{FileVersion, StagedFile};
use lofty::config::WriteOptions;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag};
use std::io::Seek;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioMetadataTags {
    pub version: Option<FileVersion>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: String,
    pub track_number: String,
    pub disc_number: String,
    pub genre: String,
    pub comment: String,
}

impl AudioMetadataTags {
    /// Прочитать теги из аудиофайла.
    pub fn read_from_file(path: &Path) -> anyhow::Result<Self> {
        let version = FileVersion::read(path)?;
        let tagged_file = Probe::open(path)?.read()?;
        version.verify(path)?;
        let tag = tagged_file
            .primary_tag()
            .or_else(|| tagged_file.first_tag());
        Ok(Self::from_tag(version, tag))
    }

    fn from_tag(version: FileVersion, tag: Option<&Tag>) -> Self {
        let text = |key| {
            tag.and_then(|t| t.get_string(key))
                .unwrap_or_default()
                .to_owned()
        };
        Self {
            version: Some(version),
            title: text(ItemKey::TrackTitle),
            artist: text(ItemKey::TrackArtist),
            album: text(ItemKey::AlbumTitle),
            album_artist: text(ItemKey::AlbumArtist),
            year: tag
                .and_then(|t| {
                    t.get_string(ItemKey::Year)
                        .or_else(|| t.get_string(ItemKey::RecordingDate))
                })
                .unwrap_or_default()
                .to_owned(),
            track_number: text(ItemKey::TrackNumber),
            disc_number: text(ItemKey::DiscNumber),
            genre: text(ItemKey::Genre),
            comment: text(ItemKey::Comment),
        }
    }

    /// Записать обновлённые теги в аудиофайл без перезаписи аудиодорожки.
    pub fn save_to_file(&self, path: &Path) -> anyhow::Result<FileVersion> {
        let version = self
            .version
            .ok_or_else(|| anyhow::anyhow!("заново откройте теги"))?;
        version.verify(path)?;
        let mut tagged_file = Probe::open(path)?.read()?;
        let tag_type = tagged_file.primary_tag_type();
        let tag = match tagged_file.tag_mut(tag_type) {
            Some(t) => t,
            None => {
                tagged_file.insert_tag(Tag::new(tag_type));
                tagged_file
                    .tag_mut(tag_type)
                    .ok_or_else(|| anyhow::anyhow!("формат тегов не поддерживается"))?
            }
        };

        // Keep unrelated fields, additional artists, pictures and number totals intact.
        for (key, value) in [
            (ItemKey::TrackTitle, &self.title),
            (ItemKey::TrackArtist, &self.artist),
            (ItemKey::AlbumTitle, &self.album),
            (ItemKey::AlbumArtist, &self.album_artist),
            (ItemKey::TrackNumber, &self.track_number),
            (ItemKey::DiscNumber, &self.disc_number),
            (ItemKey::Genre, &self.genre),
            (ItemKey::Comment, &self.comment),
        ] {
            if tag.get_string(key).unwrap_or_default() == value {
                continue;
            }
            if value.is_empty() {
                tag.remove_key(key);
                continue;
            }
            if matches!(key, ItemKey::DiscNumber | ItemKey::TrackNumber) {
                anyhow::ensure!(
                    value.parse::<u16>().is_ok_and(|n| n > 0),
                    "Номер диска и трека должен быть от 1 до 65535"
                );
            }
            anyhow::ensure!(
                !value.contains('\0') && tag.insert_text(key, value.clone()),
                "Не удалось записать поле {key:?}"
            );
        }
        let old_date = tag
            .get_string(ItemKey::Year)
            .or_else(|| tag.get_string(ItemKey::RecordingDate));
        if old_date.unwrap_or_default() != self.year {
            tag.remove_key(ItemKey::Year);
            tag.remove_key(ItemKey::RecordingDate);
            if !self.year.is_empty() {
                anyhow::ensure!(
                    !self.year.contains('\0')
                        && tag.insert_text(ItemKey::RecordingDate, self.year.clone()),
                    "Некорректная дата"
                );
            }
        }

        StagedFile::write(path, |file, _| {
            std::io::copy(&mut std::fs::File::open(path)?, file)?;
            file.rewind()?;
            tag.save_to(file, WriteOptions::default())?;
            file.rewind()?;
            let saved = lofty::read_from(file)?;
            let primary = saved.primary_tag().or_else(|| saved.first_tag());
            anyhow::ensure!(
                &Self::from_tag(version, primary) == self,
                "Формат файла не сохранил все поля. Исходный файл не изменён"
            );
            anyhow::ensure!(
                primary.map(Tag::pictures).unwrap_or_default() == tag.pictures(),
                "Не удалось сохранить обложку"
            );
            Ok(())
        })?
        .replace(path, version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_disc_and_comment_preserves_flac_cover() {
        let dir = crate::files::test_dir();
        let path = dir.join("диск.flac");
        let fixture = include_bytes!("../../tests/fixtures/cover.flac");
        std::fs::write(&path, fixture).unwrap();
        let cover = || {
            let file = Probe::open(&path).unwrap().read().unwrap();
            file.primary_tag().unwrap().pictures()[0].data().to_vec()
        };
        let original = cover();
        let mut tags = AudioMetadataTags::read_from_file(&path).unwrap();
        tags.disc_number = "bad".into();
        assert!(tags.save_to_file(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), fixture.as_slice());
        for (disc, comment) in [("2", "Пример"), ("", "")] {
            tags.disc_number = disc.into();
            tags.comment = comment.into();
            tags.save_to_file(&path).unwrap();
            tags = AudioMetadataTags::read_from_file(&path).unwrap();
            assert_eq!(tags.disc_number, disc);
            assert_eq!(tags.comment, comment);
            assert_eq!(cover(), original);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_tags_roundtrip() {
        let temp_dir = crate::files::test_dir();
        let _ = std::fs::create_dir_all(&temp_dir);
        let test_file = temp_dir.join("test_tags.wav");

        let pcm = vec![0.0_f32; 4800];
        crate::audio::export::write_wav_file(
            &test_file,
            &pcm,
            48000,
            2,
            crate::audio::export::WavBitDepth::Pcm16,
        )
        .expect("write test wav");

        let initial_tags = AudioMetadataTags {
            version: Some(FileVersion::read(&test_file).unwrap()),
            title: "Test Track".into(),
            artist: "Test Artist".into(),
            album: "Test Album".into(),
            album_artist: "Test Album Artist".into(),
            year: "2026".into(),
            track_number: "7".into(),
            disc_number: "3".into(),
            genre: "Electronic".into(),
            comment: "Заметка ★".into(),
        };

        initial_tags
            .save_to_file(&test_file)
            .expect("save tags to wav");
        let read_tags = AudioMetadataTags::read_from_file(&test_file).expect("read tags from wav");

        assert_eq!(read_tags.title, "Test Track");
        assert_eq!(read_tags.artist, "Test Artist");
        assert_eq!(read_tags.album, "Test Album");
        assert_eq!(read_tags.disc_number, "3");
        assert_eq!(read_tags.comment, "Заметка ★");
        assert_eq!(read_tags.year, "2026");

        let edited = std::fs::read(&test_file).unwrap();
        assert!(initial_tags.save_to_file(&test_file).is_err());
        assert_eq!(std::fs::read(&test_file).unwrap(), edited);
        let _ = std::fs::remove_file(&test_file);
        let _ = std::fs::remove_dir(&temp_dir);
    }
}
