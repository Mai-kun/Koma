//! Read-only, bounded classic ZIP/CBZ image pages. Never extract paths.

use anyhow::{Context, Result, ensure};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use zip::{
    CompressionMethod, ZipArchive,
    read::{ArchiveOffset, Config, ZipReadOptions},
};

const MAX_ARCHIVE_BYTES: u64 = 512 << 20;
const MAX_CENTRAL_BYTES: u64 = 16 << 20;
const MAX_ENTRIES: usize = 4096;
const MAX_ENTRY_BYTES: u64 = 64 << 20;
const MAX_DECLARED_BYTES: u64 = 1 << 30;
const MAX_NAME: usize = 1024;
const EOCD_BYTES: usize = 22;
// Include the one-byte-larger scan bound used by the ZIP reader itself.
const MAX_EOCD_TAIL: u64 = 65_536 + EOCD_BYTES as u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchivePage {
    pub index: u32,
    pub count: u32,
    pub ordinal: usize,
    pub name: String,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
}

pub(crate) fn is_archive_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip") || ext.eq_ignore_ascii_case("cbz"))
}

fn safe_name(name: &str) -> bool {
    let path = name.strip_suffix('/').unwrap_or(name);
    !path.is_empty()
        && name.len() <= MAX_NAME
        && !name.contains(['\\', ':'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn safe_raw_name(name: &[u8]) -> bool {
    let path = name.strip_suffix(b"/").unwrap_or(name);
    !path.is_empty()
        && name.len() <= MAX_NAME
        && !name
            .iter()
            .any(|&b| b <= 0x1f || b == 0x7f || matches!(b, b'\\' | b':'))
        && path
            .split(|&b| b == b'/')
            .all(|part| part != b"" && part != b"." && part != b"..")
}

fn image_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ["jpg", "jpeg", "png", "jpe", "jfif"]
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
    })
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("fixed field"))
}

struct EndDirectory {
    count: usize,
    offset: u64,
}

/// Validate the bounded classic central directory *before* ZipArchive can
/// allocate based on its counts. The library then independently parses and
/// validates local/central consistency; no custom decompressor is involved.
fn preflight(reader: &mut (impl Read + Seek)) -> Result<EndDirectory> {
    let len = reader.seek(SeekFrom::End(0))?;
    ensure!(
        (EOCD_BYTES as u64..=MAX_ARCHIVE_BYTES).contains(&len),
        "ZIP: archive size outside the supported bound"
    );
    let tail_len = len.min(MAX_EOCD_TAIL) as usize;
    let mut tail = vec![0; tail_len];
    reader.seek(SeekFrom::End(-(tail_len as i64)))?;
    reader.read_exact(&mut tail)?;
    let mut candidates = (0..=tail_len - EOCD_BYTES).filter(|&i| {
        tail[i..].starts_with(b"PK\x05\x06")
            && i + EOCD_BYTES + usize::from(le16(&tail, i + 20)) == tail_len
    });
    let i = candidates.next().context("ZIP: missing directory end")?;
    ensure!(candidates.next().is_none(), "ZIP: ambiguous directory end");
    // The library can try earlier EOCD signatures when a candidate fails.
    // Reject ambiguity even if a second signature would only describe
    // trailing bytes under our stricter classic-archive policy.
    ensure!(
        tail.windows(4).filter(|s| *s == b"PK\x05\x06").count() == 1,
        "ZIP: multiple directory-end signatures"
    );
    let end = &tail[i..i + EOCD_BYTES];
    ensure!(
        le16(end, 4) == 0 && le16(end, 6) == 0 && le16(end, 8) == le16(end, 10),
        "ZIP: split archives are unsupported"
    );
    let count = usize::from(le16(end, 10));
    let size = u64::from(le32(end, 12));
    let offset = u64::from(le32(end, 16));
    let eocd_offset = len - tail_len as u64 + i as u64;
    ensure!(
        count > 0
            && count <= MAX_ENTRIES
            && size >= 46 * count as u64
            && size <= MAX_CENTRAL_BYTES
            && offset.checked_add(size) == Some(eocd_offset),
        "ZIP: unsupported or oversized classic directory"
    );
    if eocd_offset >= 20 {
        let mut marker = [0; 4];
        reader.seek(SeekFrom::Start(eocd_offset - 20))?;
        reader.read_exact(&mut marker)?;
        ensure!(marker != *b"PK\x06\x07", "ZIP64 is unsupported");
    }
    // EOCD size/offset must be exact; ZIP64 locator and trailing data are
    // excluded. A small archive must not smuggle ZIP64 sentinel entries.
    let mut central = vec![0; size as usize];
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(&mut central)?;
    let mut rest = central.as_slice();
    let mut declared_total = 0u64;
    for _ in 0..count {
        let header = rest.get(..46).context("ZIP: truncated directory entry")?;
        ensure!(
            header.starts_with(b"PK\x01\x02"),
            "ZIP: invalid directory entry"
        );
        let flags = le16(header, 8);
        let method = le16(header, 10);
        let packed = u64::from(le32(header, 20));
        let size = u64::from(le32(header, 24));
        let name_len = usize::from(le16(header, 28));
        let extra_len = usize::from(le16(header, 30));
        let comment_len = usize::from(le16(header, 32));
        let local_offset = u64::from(le32(header, 42));
        ensure!(
            flags & (1 | 0x40) == 0 && matches!(method, 0 | 8),
            "ZIP: encrypted or unsupported compression"
        );
        ensure!(
            le16(header, 34) == 0
                && local_offset < offset
                && packed <= MAX_ARCHIVE_BYTES
                && size <= MAX_ENTRY_BYTES
                && size <= packed.saturating_mul(200).saturating_add(1 << 20)
                && (method != 0 || packed == size)
                && (1..=MAX_NAME).contains(&name_len),
            "ZIP: unsupported entry or decompression limit"
        );
        declared_total = declared_total
            .checked_add(size)
            .context("ZIP: size overflow")?;
        ensure!(
            declared_total <= MAX_DECLARED_BYTES,
            "ZIP: total image data too large"
        );
        let body = rest
            .get(46..46 + name_len + extra_len + comment_len)
            .context("ZIP: truncated directory metadata")?;
        ensure!(
            safe_raw_name(&body[..name_len]),
            "ZIP: unsafe raw member name"
        );
        // Even a small ZIP64 extended field is outside the classic subset.
        let mut extra = &body[name_len..name_len + extra_len];
        while !extra.is_empty() {
            ensure!(extra.len() >= 4, "ZIP: malformed extra metadata");
            let id = le16(extra, 0);
            let bytes = usize::from(le16(extra, 2));
            ensure!(id != 1, "ZIP64 is unsupported");
            extra = extra
                .get(4 + bytes..)
                .context("ZIP: truncated extra metadata")?;
        }
        rest = &rest[46 + body.len()..];
    }
    ensure!(rest.is_empty(), "ZIP: directory length mismatch");
    reader.seek(SeekFrom::Start(0))?;
    Ok(EndDirectory { count, offset })
}

/// Numeric-aware ASCII order, with raw-name tie breaker; compare digit
/// strings by length/bytes rather than parsing untrusted integers.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a_bytes, b_bytes) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a_bytes.len() && j < b_bytes.len() {
        let (x, y) = (a_bytes[i], b_bytes[j]);
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let end_i = i + a_bytes[i..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            let end_j = j + b_bytes[j..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            let digits_i = &a_bytes[i..end_i];
            let digits_j = &b_bytes[j..end_j];
            let nz_i = digits_i
                .iter()
                .position(|&d| d != b'0')
                .unwrap_or(digits_i.len());
            let nz_j = digits_j
                .iter()
                .position(|&d| d != b'0')
                .unwrap_or(digits_j.len());
            let x = &digits_i[nz_i..];
            let y = &digits_j[nz_j..];
            let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if order != Ordering::Equal {
                return order;
            }
            i = end_i;
            j = end_j;
        } else {
            let order = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
            if order != Ordering::Equal {
                return order;
            }
            i += 1;
            j += 1;
        }
    }
    (a_bytes.len() - i)
        .cmp(&(b_bytes.len() - j))
        .then_with(|| a.cmp(b))
}

fn read_from(reader: &mut (impl Read + Seek), index: u32) -> Result<(ArchivePage, Vec<u8>)> {
    ensure!(index < MAX_ENTRIES as u32, "ZIP: page index exceeds limit");
    let directory = preflight(reader)?;
    let mut archive = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        reader,
    )?;
    ensure!(
        archive.len() == directory.count
            && archive.offset() == 0
            && archive.central_directory_start() == directory.offset
            && !archive.has_duplicate_names()
            && archive.raw_zip64_extensible_data_sector().is_none(),
        "ZIP: ambiguous or unsupported directory"
    );
    archive.validate_header_consistency()?;
    let mut names = HashSet::new();
    let mut pages = Vec::new();
    for ordinal in 0..archive.len() {
        let entry = archive.by_index_raw(ordinal)?;
        let name = entry.name()?.into_owned();
        ensure!(
            safe_name(&name) && names.insert(name.clone()),
            "ZIP: unsafe or duplicate member name"
        );
        ensure!(
            !entry.encrypted() && !entry.is_symlink(),
            "ZIP: encrypted and symbolic-link entries are unsupported"
        );
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            ensure!(
                kind == 0
                    || (entry.is_dir() && kind == 0o040000)
                    || (!entry.is_dir() && kind == 0o100000),
                "ZIP: unsupported non-regular member"
            );
        }
        ensure!(
            matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) && entry.size() <= MAX_ENTRY_BYTES
                && entry.compressed_size() <= MAX_ARCHIVE_BYTES,
            "ZIP: unsupported compression or oversized member"
        );
        if !entry.is_dir() && image_name(&name) {
            pages.push(ArchivePage {
                index: 0,
                count: 0,
                ordinal,
                name,
                crc32: entry.crc32(),
                compressed_size: entry.compressed_size(),
                uncompressed_size: entry.size(),
            });
        }
    }
    pages.sort_by(|a, b| natural_cmp(&a.name, &b.name).then(a.ordinal.cmp(&b.ordinal)));
    let count = pages.len() as u32;
    let mut page = pages
        .into_iter()
        .nth(index as usize)
        .context("ZIP: no supported JPEG/PNG image at this page")?;
    page.index = index;
    page.count = count;
    let entry = archive.by_index_with_options(
        page.ordinal,
        ZipReadOptions::new().enforce_header_consistency(true),
    )?;
    ensure!(
        entry.name()?.as_ref() == page.name
            && entry.size() == page.uncompressed_size
            && entry.crc32() == page.crc32
            && entry.compressed_size() == page.compressed_size,
        "ZIP: selected page metadata changed"
    );
    // The extra byte allows the library to read EOF and check CRC even when
    // the declared size is exactly the cap. A longer output is never accepted.
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(page.uncompressed_size as usize)?;
    entry
        .take(page.uncompressed_size + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == page.uncompressed_size,
        "ZIP: incorrect member length"
    );
    Ok((page, bytes))
}

pub(crate) fn read_page(
    path: &Path,
    index: u32,
    expected: crate::files::FileVersion,
) -> Result<(ArchivePage, Vec<u8>)> {
    expected.verify(path)?;
    let mut file = std::fs::File::open(path)?;
    let result = read_open_page(&mut file, index, expected);
    expected.verify(path)?;
    result
}

fn read_open_page(
    file: &mut std::fs::File,
    index: u32,
    expected: crate::files::FileVersion,
) -> Result<(ArchivePage, Vec<u8>)> {
    use crate::files::FileVersion;
    ensure!(
        FileVersion::from_file(file)? == expected,
        "ZIP: opened source changed"
    );
    let result = read_from(file, index);
    ensure!(
        FileVersion::from_file(file)? == expected,
        "ZIP: opened source changed during read"
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    fn fixture(entries: &[(&str, &[u8], zip::CompressionMethod)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for &(name, data, method) in entries {
            writer
                .start_file(
                    name,
                    SimpleFileOptions::default().compression_method(method),
                )
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn archive_selection_natural_order_stored_and_deflated() {
        let data = fixture(&[
            (
                "folder/page10.png",
                b"second",
                zip::CompressionMethod::Deflated,
            ),
            ("folder/page2.jpg", b"first", zip::CompressionMethod::Stored),
            ("note.txt", b"ignored", zip::CompressionMethod::Stored),
        ]);
        let mut reader = Cursor::new(data.clone());
        let (first, content) = read_from(&mut reader, 0).unwrap();
        assert_eq!((first.index, first.count, first.ordinal), (0, 2, 1));
        assert_eq!(first.name, "folder/page2.jpg");
        assert_eq!(content, b"first");
        let mut reader = Cursor::new(data.clone());
        let (second, content) = read_from(&mut reader, 1).unwrap();
        assert_eq!(second.name, "folder/page10.png");
        assert_eq!(content, b"second");
        assert!(read_from(&mut Cursor::new(data), 2).is_err());
    }

    #[test]
    fn archive_read_requires_actual_open_file_identity() {
        use crate::files::FileVersion;
        use std::fs::{self, File};
        let dir = crate::files::test_dir();
        let original = dir.join("original.cbz");
        let other = dir.join("other.cbz");
        let bytes = fixture(&[("a.png", b"original", zip::CompressionMethod::Stored)]);
        let replacement = fixture(&[("a.png", b"replaced", zip::CompressionMethod::Stored)]);
        fs::write(&original, &bytes).unwrap();
        fs::write(&other, &replacement).unwrap();
        let expected = FileVersion::read(&original).unwrap();
        let mut file = File::options().read(true).write(true).open(&other).unwrap();
        // Matching size and modification time cannot substitute for the
        // identity of the handle whose bytes are actually being read.
        file.set_modified(fs::metadata(&original).unwrap().modified().unwrap())
            .unwrap();
        drop(file);
        let mut file = File::open(&other).unwrap();
        assert_eq!(file.metadata().unwrap().len(), bytes.len() as u64);
        assert_ne!(FileVersion::from_file(&file).unwrap(), expected);
        expected.verify(&original).unwrap();
        assert!(read_open_page(&mut file, 0, expected).is_err());
        drop(file);
        assert_eq!(read_page(&original, 0, expected).unwrap().1, b"original");
        assert!(read_page(&other, 0, expected).is_err());
        fs::remove_file(original).unwrap();
        fs::remove_file(other).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn archive_names_cannot_escape_or_alias_disk_paths() {
        for name in [
            "",
            "/abs.jpg",
            "../x.jpg",
            "a/../x.png",
            "a/./x.png",
            "C:/x.jpg",
            "a\\b.png",
            "a//b.png",
            "a/\0b.png",
            "a/\nb.png",
        ] {
            assert!(!safe_name(name), "accepted {name:?}");
        }
        assert!(safe_name("folder/страница 1.jpg"));
        assert!(safe_name("folder/"));
        assert!(is_archive_path(Path::new("漫画.CBZ")));
        assert!(!is_archive_path(Path::new("archive.cbr")));
    }

    #[test]
    fn archive_rejects_symbolic_links_and_unsafe_members() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_symlink("alias.png", "image.png", SimpleFileOptions::default())
            .unwrap();
        let archive = writer.finish().unwrap().into_inner();
        assert!(read_from(&mut Cursor::new(archive), 0).is_err());

        let data = fixture(&[("../image.png", b"file", zip::CompressionMethod::Stored)]);
        assert!(read_from(&mut Cursor::new(data), 0).is_err());
    }

    #[test]
    fn archive_rejects_metadata_outside_supported_limits() {
        let data = fixture(&[("image.png", b"file", zip::CompressionMethod::Deflated)]);
        let eocd = data.len() - EOCD_BYTES;
        let central = le32(&data[eocd..], 16) as usize;
        let mut excessive = data;
        let packed = u64::from(le32(&excessive[central..], 20));
        let size = (packed * 200 + (1 << 20) + 1) as u32;
        excessive[central + 24..central + 28].copy_from_slice(&size.to_le_bytes());
        assert!(preflight(&mut Cursor::new(excessive)).is_err());
    }

    #[test]
    fn archive_rejects_bad_eocd_counts_and_corrupt_entry() {
        let data = fixture(&[("a.png", b"abcdef", zip::CompressionMethod::Stored)]);
        let eocd = data.len() - 22;
        let mut bad = data.clone();
        bad[eocd + 8..eocd + 12].copy_from_slice(&[0x01, 0x10, 0x01, 0x10]); // 4097
        assert!(preflight(&mut Cursor::new(bad)).is_err());
        let mut bad = data.clone();
        bad[eocd + 4..eocd + 6].copy_from_slice(&1u16.to_le_bytes());
        assert!(preflight(&mut Cursor::new(bad)).is_err());
        let mut bad = data.clone();
        bad[eocd + 12..eocd + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(preflight(&mut Cursor::new(bad)).is_err());
        let mut bad = data.clone();
        let content = bad.windows(6).position(|w| w == b"abcdef").unwrap();
        bad[content] ^= 0x20;
        assert!(read_from(&mut Cursor::new(bad), 0).is_err());
        assert!(read_from(&mut Cursor::new(data[..eocd].to_vec()), 0).is_err());
    }

    #[test]
    fn archive_rejects_duplicate_names_mismatched_headers_and_entry_limits() {
        let data = fixture(&[
            ("a.png", b"alpha", zip::CompressionMethod::Deflated),
            ("b.png", b"bravo", zip::CompressionMethod::Deflated),
        ]);
        let mut bad = data.clone();
        let positions: Vec<_> = bad
            .windows(5)
            .enumerate()
            .filter_map(|(i, name)| (name == b"b.png").then_some(i))
            .collect();
        assert_eq!(positions.len(), 2);
        for i in positions {
            bad[i] = b'a';
        }
        assert!(read_from(&mut Cursor::new(bad), 0).is_err());

        let mut bad = data.clone();
        let local = bad.windows(5).position(|name| name == b"b.png").unwrap();
        bad[local] = b'c';
        assert!(read_from(&mut Cursor::new(bad), 0).is_err());

        let eocd = data.len() - EOCD_BYTES;
        let central = le32(&data[eocd..], 16) as usize;
        let mut bad = data.clone();
        bad[central + 24..central + 28]
            .copy_from_slice(&((MAX_ENTRY_BYTES + 1) as u32).to_le_bytes());
        assert!(preflight(&mut Cursor::new(bad)).is_err());
        let mut bad = data.clone();
        bad[central + 8] |= 1; // encryption flag
        assert!(preflight(&mut Cursor::new(bad)).is_err());
        let mut bad = data;
        bad[central + 10..central + 12].copy_from_slice(&99u16.to_le_bytes());
        assert!(preflight(&mut Cursor::new(bad)).is_err());
    }
}
