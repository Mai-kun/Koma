//! Редактор тегов аудиофайлов на чистом Rust (lofty).
//!
//! Читает и записывает метаданные (Title, Artist, Album, Album Artist, Year,
//! Track Number, Genre) напрямую в файл без перекодирования аудиопотока и без FFmpeg.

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
    pub genre: String,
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
        let mut meta = Self {
            version: Some(version),
            ..Self::default()
        };
        if let Some(tag) = tag {
            if let Some(t) = tag.title() {
                meta.title = t.to_string();
            }
            if let Some(a) = tag.artist() {
                meta.artist = a.to_string();
            }
            if let Some(al) = tag.album() {
                meta.album = al.to_string();
            }
            if let Some(aa) = tag.get_string(ItemKey::AlbumArtist) {
                meta.album_artist = aa.to_string();
            }
            if let Some(y) = tag.get_string(ItemKey::Year) {
                meta.year = y.to_string();
            } else if let Some(d) = tag.get_string(ItemKey::RecordingDate) {
                meta.year = d.to_string();
            }
            if let Some(tr) = tag.track() {
                meta.track_number = tr.to_string();
            } else if let Some(tr) = tag.get_string(ItemKey::TrackNumber) {
                meta.track_number = tr.to_string();
            }
            if let Some(g) = tag.genre() {
                meta.genre = g.to_string();
            } else if let Some(g) = tag.get_string(ItemKey::Genre) {
                meta.genre = g.to_string();
            }
        }
        Ok(meta)
    }

    /// Записать обновлённые теги в аудиофайл без перезаписи аудиодорожки.
    pub fn save_to_file(&self, path: &Path) -> anyhow::Result<()> {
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

        if self.title.is_empty() {
            tag.remove_title();
        } else {
            tag.set_title(self.title.clone());
        }

        if self.artist.is_empty() {
            tag.remove_artist();
        } else {
            tag.set_artist(self.artist.clone());
        }

        if self.album.is_empty() {
            tag.remove_album();
        } else {
            tag.set_album(self.album.clone());
        }

        if self.album_artist.is_empty() {
            tag.remove_key(ItemKey::AlbumArtist);
        } else {
            tag.insert_text(ItemKey::AlbumArtist, self.album_artist.clone());
        }

        if self.year.is_empty() {
            tag.remove_key(ItemKey::Year);
            tag.remove_key(ItemKey::RecordingDate);
        } else {
            tag.insert_text(ItemKey::Year, self.year.clone());
        }

        if self.track_number.is_empty() {
            tag.remove_track();
            tag.remove_key(ItemKey::TrackNumber);
        } else if let Ok(tr) = self.track_number.trim().parse::<u32>() {
            tag.set_track(tr);
        } else {
            tag.insert_text(ItemKey::TrackNumber, self.track_number.clone());
        }

        if self.genre.is_empty() {
            tag.remove_genre();
            tag.remove_key(ItemKey::Genre);
        } else {
            tag.set_genre(self.genre.clone());
        }

        StagedFile::write(path, |file, _| {
            std::io::copy(&mut std::fs::File::open(path)?, file)?;
            file.rewind()?;
            tag.save_to(file, WriteOptions::default())?;
            Ok(())
        })?
        .replace(path, version)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            genre: "Electronic".into(),
        };

        initial_tags
            .save_to_file(&test_file)
            .expect("save tags to wav");
        let read_tags = AudioMetadataTags::read_from_file(&test_file).expect("read tags from wav");

        assert_eq!(read_tags.title, "Test Track");
        assert_eq!(read_tags.artist, "Test Artist");
        assert_eq!(read_tags.album, "Test Album");

        let edited = std::fs::read(&test_file).unwrap();
        assert!(initial_tags.save_to_file(&test_file).is_err());
        assert_eq!(std::fs::read(&test_file).unwrap(), edited);
        let _ = std::fs::remove_file(&test_file);
        let _ = std::fs::remove_dir(&temp_dir);
    }
}
