//! Worker-only Windows still decoding. Open a specific installed decoder
//! over the already bounded file snapshot, never by reopening its path.

use super::image_pass::{DecodedImage, Pixels, TiffPage, apply_exif_orientation, from_pixels};
use crate::media::exif;
use anyhow::{Context, Result, ensure};
use std::ptr::null;
use windows::Win32::{
    Foundation::RPC_E_CHANGED_MODE,
    Graphics::Imaging::*,
    System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    },
};

pub(super) fn detect(bytes: &[u8]) -> Option<&'static str> {
    if exif::is_tiff(bytes) {
        return Some("TIFF");
    }
    if bytes.get(4..8)? != b"ftyp" {
        return None;
    }
    match bytes.get(8..12)? {
        b"avif" => Some("AVIF"),
        b"heic" | b"heix" => Some("HEIC"),
        b"mif1" => Some("HEIF"),
        _ => None,
    }
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: exactly one matching successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }
}

fn dimensions(width: u32, height: u32, wide: bool) -> Result<usize> {
    // Leave room for the codec's own buffers and for a possible orientation bake.
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        width != 0
            && height != 0
            && width.max(height) <= 65_535
            && pixels <= (256 << 20) / if wide { 8 } else { 4 },
        "Размер изображения превышает предел декодера Windows"
    );
    Ok(pixels as usize * 4)
}

// On some systems the HEIF decoder returns opaque BGR8 even for a 10-bit
// or transparent AVIF. Inspect only item properties, never the compressed
// image. Check all items conservatively, including auxiliary images.
fn check_heif(bytes: &[u8], wide: bool, alpha: bool) -> Result<()> {
    fn properties(
        mut data: &[u8],
        depth: u8,
        budget: &mut usize,
        wide: bool,
        alpha: bool,
    ) -> Result<()> {
        const BAD: &str = "Некорректные метаданные HEIF";
        while !data.is_empty() {
            *budget = budget.checked_sub(1).context(BAD)?;
            let head = data.first_chunk::<8>().context(BAD)?;
            let kind = &head[4..];
            let (start, end) = match u32::from_be_bytes(head[..4].try_into()?) {
                0 => (8, data.len()),
                1 => (
                    16,
                    usize::try_from(u64::from_be_bytes(
                        data.get(8..16).context(BAD)?.try_into()?,
                    ))?,
                ),
                n => (8, n as usize),
            };
            let payload = data.get(start..end).context(BAD)?;
            data = &data[end..];
            match (depth, kind) {
                (0, b"meta") => properties(payload.get(4..).context(BAD)?, 1, budget, wide, alpha)?,
                (1, b"iprp") | (2, b"ipco") => properties(payload, depth + 1, budget, wide, alpha)?,
                (3, b"auxC") if !alpha => {
                    let name = payload
                        .get(4..)
                        .context(BAD)?
                        .split(|&b| b == 0)
                        .next()
                        .context(BAD)?;
                    ensure!(
                        !name.ends_with(b":alpha") && !name.ends_with(b":auxid:1"),
                        "Декодер Windows не передаёт прозрачность HEIF"
                    );
                }
                (3, _) if !wide => {
                    let high = match kind {
                        b"pixi" => {
                            let samples = payload.get(5..).context(BAD)?;
                            ensure!(samples.len() == usize::from(payload[4]), BAD);
                            samples.iter().any(|&v| v > 8)
                        }
                        b"av1C" => payload.get(2).context(BAD)? & 0x40 != 0,
                        b"hvcC" => payload.get(17..19).context(BAD)?.iter().any(|v| v & 7 != 0),
                        _ => false,
                    };
                    ensure!(!high, "Декодер Windows снижает глубину цвета HEIF до 8 бит");
                }
                _ => {}
            }
        }
        Ok(())
    }
    properties(bytes, 0, &mut 2048, wide, alpha)
}

fn profile_name(factory: &IWICImagingFactory, frame: &IWICBitmapFrameDecode) -> Option<String> {
    // SAFETY: optional metadata only. Both COM objects belong to this worker.
    unsafe {
        let mut count = 0;
        let context = factory.CreateColorContext().ok()?;
        let mut contexts = [Some(context)];
        frame.GetColorContexts(&mut contexts, &mut count).ok()?;
        let profile = contexts[0].as_ref()?;
        if count != 1 || profile.GetType().ok()? != WICColorContextProfile {
            return None;
        }
        let mut len = 0;
        profile.GetProfileBytes(&mut [], &mut len).ok()?;
        if !(132..=4_194_304).contains(&len) {
            return None;
        }
        let mut data = vec![0; len as usize];
        profile.GetProfileBytes(&mut data, &mut len).ok()?;
        exif::icc_profile_name(data.get(..len as usize)?)
    }
}

pub(super) fn decode(bytes: &[u8], label: &str) -> Result<Option<DecodedImage>> {
    decode_page(bytes, label, 0)
}

pub(super) fn decode_page(bytes: &[u8], label: &str, index: u32) -> Result<Option<DecodedImage>> {
    let Some(format) = detect(bytes) else {
        ensure!(index == 0, "Выбор страницы поддерживается только для TIFF");
        return Ok(None);
    };
    ensure!(bytes.len() <= 1 << 30, "Файл изображения превышает 1 ГиБ");
    let tiff = if format == "TIFF" {
        Some(
            exif::tiff_page_info(bytes, index)
                .context("TIFF: неверный индекс, повреждённый каталог или более 4096 страниц")?,
        )
    } else {
        ensure!(index == 0, "Выбор страницы поддерживается только для TIFF");
        None
    };
    let (class, hint) = match format {
        "TIFF" => (CLSID_WICTiffDecoder, "Проверьте файл TIFF и тип сжатия"),
        "AVIF" => (
            CLSID_WICHeifDecoder,
            "Проверьте файл AVIF и наличие расширений HEIF и AV1 в Windows",
        ),
        _ => (
            CLSID_WICHeifDecoder,
            "Проверьте файл HEIF и наличие расширений HEIF и HEVC в Windows",
        ),
    };
    // A worker might already have a different COM apartment. Never change
    // that apartment or balance an initialization owned by another caller.
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _apartment = if init == RPC_E_CHANGED_MODE {
        None
    } else {
        init.ok()?;
        Some(Apartment)
    };
    // SAFETY: all interfaces are local and dropped before the worker's
    // apartment and the immutable input. Only the decoder reads this stream.
    let (factory, frame) = unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let decoder: IWICBitmapDecoder =
            CoCreateInstance(&class, None, CLSCTX_INPROC_SERVER).context(hint)?;
        decoder
            .Initialize(&stream, WICDecodeMetadataCacheOnDemand)
            .context(hint)?;
        // Validate the native frame count against the bounded top-level TIFF
        // chain. Other WIC formats remain single-primary-image only.
        let count = decoder.GetFrameCount().context(hint)?;
        if let Some((expected, _)) = tiff {
            ensure!(
                count == expected,
                "TIFF: число кадров Windows не совпадает с каталогом страниц"
            );
        } else {
            ensure!(count == 1, "Поддерживается только один снимок {format}");
        }
        let frame = decoder.GetFrame(index).context(hint)?;
        (factory, frame)
    };
    let (mut width, mut height) = (0, 0);
    // SAFETY: frame is live and pointers refer to writable local integers.
    let src = unsafe {
        frame.GetSize(&mut width, &mut height).context(hint)?;
        frame.GetPixelFormat().context(hint)?
    };
    #[expect(non_upper_case_globals, reason = "WIC GUID names from windows-rs")]
    let (wide, alpha) = match src {
        GUID_WICPixelFormat16bppGray
        | GUID_WICPixelFormat48bppRGB
        | GUID_WICPixelFormat48bppBGR
        | GUID_WICPixelFormat64bppRGB => (true, false),
        GUID_WICPixelFormat64bppBGRA
        | GUID_WICPixelFormat64bppRGBA
        | GUID_WICPixelFormat64bppPRGBA
        | GUID_WICPixelFormat64bppPBGRA => (true, true),
        GUID_WICPixelFormatBlackWhite
        | GUID_WICPixelFormat2bppGray
        | GUID_WICPixelFormat4bppGray
        | GUID_WICPixelFormat8bppGray
        | GUID_WICPixelFormat1bppIndexed
        | GUID_WICPixelFormat2bppIndexed
        | GUID_WICPixelFormat4bppIndexed
        | GUID_WICPixelFormat8bppIndexed
        | GUID_WICPixelFormat24bppBGR
        | GUID_WICPixelFormat24bppRGB
        | GUID_WICPixelFormat32bppBGR
        | GUID_WICPixelFormat32bppRGB => (false, false),
        GUID_WICPixelFormat32bppBGRA
        | GUID_WICPixelFormat32bppRGBA
        | GUID_WICPixelFormat32bppPBGRA
        | GUID_WICPixelFormat32bppPRGBA => (false, true),
        _ => anyhow::bail!(
            "{format}: неподдерживаемая глубина или цветовая модель Windows ({src:?})"
        ),
    };
    if format != "TIFF" {
        check_heif(bytes, wide, alpha)?;
    }
    let count = dimensions(width, height, wide)?;
    let dst = if wide {
        GUID_WICPixelFormat64bppRGBA
    } else {
        GUID_WICPixelFormat32bppRGBA
    };
    // SAFETY: output size, stride and byte count fit WIC's UINT arguments.
    // A u16 buffer has no padding and all output bit patterns are valid.
    let pixels = unsafe {
        let converter = factory.CreateFormatConverter()?;
        let gray16 = src == GUID_WICPixelFormat16bppGray;
        if !gray16 {
            converter
                .Initialize(
                    &frame,
                    &dst,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .context("Windows не может преобразовать изображение в RGBA")?;
        }
        if wide {
            let mut data = Vec::<u16>::new();
            data.try_reserve_exact(count)?;
            data.resize(count, 0);
            let raw = std::slice::from_raw_parts_mut(data.as_mut_ptr().cast::<u8>(), count * 2);
            if gray16 {
                // WIC's Gray16 -> RGBA64 converter can round low bits. Expand
                // native grayscale in place, backwards to preserve unread samples.
                frame
                    .CopyPixels(null(), width * 2, &mut raw[..count / 2])
                    .context(hint)?;
                for i in (0..count / 4).rev() {
                    let v = data[i];
                    data[4 * i..][..4].copy_from_slice(&[v, v, v, u16::MAX]);
                }
            } else {
                converter.CopyPixels(null(), width * 8, raw).context(hint)?;
            }
            Pixels::U16(data)
        } else {
            let mut data = Vec::new();
            data.try_reserve_exact(count)?;
            data.resize(count, 0);
            converter
                .CopyPixels(null(), width * 4, &mut data)
                .context(hint)?;
            Pixels::U8(data)
        }
    };
    let mut image = from_pixels(label, width, height, pixels, format, alpha)?;
    image.meta.icc_name = profile_name(&factory, &frame);
    // HEIF item transforms are the decoder's responsibility. TIFF orientation
    // belongs to the selected IFD, before proxy, histogram and thumbnail creation.
    if let Some((count, orientation)) = tiff {
        image.meta.tiff_page = Some(TiffPage { index, count });
        if let Some(value) = orientation {
            apply_exif_orientation(&mut image, value);
        }
    }
    tracing::info!(target:"render", format, width, height, ?src, wide, alpha, "WIC image decoded");
    Ok(Some(image))
}

#[cfg(test)]
mod tests {
    use super::super::image_pass::{decode_image_file, decode_image_file_page};
    use super::*;

    fn three_page_gray16() -> Vec<u8> {
        // Three classic TIFF IFDs. Two identical dimensions, distinct exact
        // low-bit values; third page is rotated from 3x1 to 1x3.
        let pages: [(&[u16], u32, [u8; 4]); 3] = [
            (&[689, 65534], 1, *b"one\0"),
            (&[1, 257], 1, *b"two\0"),
            (&[123, 456, 789], 6, *b"end\0"),
        ];
        let ifd_size = 2 + 11 * 12 + 4;
        let mut pixels_offset = 8 + ifd_size * pages.len() as u32;
        let mut file = b"II*\0\x08\0\0\0".to_vec();
        for (i, (samples, orientation, make)) in pages.iter().enumerate() {
            let entries = [
                (256u16, 4u16, 1u32, samples.len() as u32),
                (257, 4, 1, 1),
                (258, 3, 1, 16),
                (259, 3, 1, 1),
                (262, 3, 1, 1),
                (271, 2, 4, u32::from_le_bytes(*make)),
                (273, 4, 1, pixels_offset),
                (274, 3, 1, *orientation),
                (277, 3, 1, 1),
                (278, 4, 1, 1),
                (279, 4, 1, samples.len() as u32 * 2),
            ];
            file.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            for (tag, kind, count, value) in entries {
                file.extend_from_slice(&tag.to_le_bytes());
                file.extend_from_slice(&kind.to_le_bytes());
                file.extend_from_slice(&count.to_le_bytes());
                file.extend_from_slice(&value.to_le_bytes());
            }
            let next = if i + 1 == pages.len() {
                0
            } else {
                8 + ifd_size * (i as u32 + 1)
            };
            file.extend_from_slice(&next.to_le_bytes());
            pixels_offset += samples.len() as u32 * 2;
        }
        for (samples, _, _) in pages {
            for sample in samples {
                file.extend_from_slice(&sample.to_le_bytes());
            }
        }
        file
    }

    #[test]
    fn tiff_indexed_gray16_and_metadata() {
        let data = three_page_gray16();
        let dir = std::env::temp_dir().join(format!(
            "koma-tiff-pages-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("pages.tiff");
        std::fs::write(&path, &data).unwrap();
        let first = decode_image_file(&path).unwrap();
        let middle = decode_image_file_page(&path, 1).unwrap();
        let last = decode_image_file_page(&path, 2).unwrap();
        for (index, image, size, expected) in [
            (0, &first, (2, 1), &[689u16, 65534][..]),
            (1, &middle, (2, 1), &[1, 257][..]),
            (2, &last, (1, 3), &[123, 456, 789][..]),
        ] {
            assert_eq!(image.meta.tiff_page, Some(TiffPage { index, count: 3 }));
            assert_eq!(image.page_index(), index);
            assert!(image.is_multipage_tiff());
            assert_eq!((image.width, image.height), size);
            assert_eq!(image.bit_depth, 16);
            let Pixels::U16(pixels) = image.pixels.as_ref() else {
                panic!("expected Gray16");
            };
            assert_eq!(
                pixels.as_slice(),
                expected
                    .iter()
                    .flat_map(|&v| [v, v, v, 65535])
                    .collect::<Vec<_>>()
            );
        }
        assert!(first.exif.iter().any(|(_, v)| v == "one"));
        assert!(middle.exif.is_empty() && last.exif.is_empty());
        assert!(!first.same_pixels(&middle));
        assert!(!middle.same_pixels(&last));
        assert!(decode_image_file_page(&path, 3).is_err());
        assert!(decode_image_file_page(&path, u32::MAX).is_err());
        let mut proxy = middle.clone();
        proxy.is_proxy = true;
        let full = proxy.ensure_full_resolution().unwrap();
        let (Pixels::U16(actual), Pixels::U16(expected)) = (full.as_ref(), middle.pixels.as_ref())
        else {
            panic!("full-resolution page lost native depth");
        };
        assert_eq!(actual, expected);
        assert_eq!(proxy.page_index(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        // FileVersion must reject a replacement even if the page still decodes
        // to the same size and samples.
        let mut replacement = data.clone();
        replacement.push(0);
        std::fs::write(&path, replacement).unwrap();
        proxy.is_proxy = true;
        assert!(proxy.ensure_full_resolution().is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn tiff_malformed_page_chain_rejected_before_decoder() {
        let mut data = three_page_gray16();
        // First IFD points to itself, making the declared sequence cyclic.
        let next = 8 + 2 + 11 * 12;
        data[next..next + 4].copy_from_slice(&8u32.to_le_bytes());
        assert!(decode_page(&data, "cyclic", 0).is_err());
        assert!(decode_page(&data[..next], "truncated", 0).is_err());
        assert!(decode_page(b"\0\0\0\x10ftypavif", "avif", 1).is_err());
    }

    #[test]
    fn no_generic_mp4_or_multi_image_route() {
        assert_eq!(detect(b"\0\0\0\x10ftypmp42"), None);
        assert_eq!(detect(b"\0\0\0\x10ftypavis"), None);
        assert_eq!(detect(b"\0\0\0\x10ftypavif"), Some("AVIF"));
        assert_eq!(detect(b"\0\0\0\x10ftypheic"), Some("HEIC"));
        assert_eq!(detect(b"\0\0\0\x10ftypmif1"), Some("HEIF"));
        assert!(dimensions(0, 1, false).is_err());
        assert!(dimensions(u32::MAX, u32::MAX, true).is_err());
        assert!(dimensions(8192, 8192, true).is_err());
    }

    #[test]
    fn reject_silent_loss_of_depth_or_alpha_and_invalid_boxes() {
        let mut bytes = b"\0\0\0\0meta\0\0\0\0\0\0\0\0iprp\0\0\0\0ipco".to_vec();
        let base = bytes.len();
        bytes.extend_from_slice(b"\0\0\0\0pixi\0\0\0\0\x03\x0a\x0a\x0a");
        assert!(check_heif(&bytes, false, false).is_err());
        assert!(check_heif(&bytes, true, false).is_ok());
        bytes.truncate(base);
        bytes.extend_from_slice(
            b"\0\0\0\0auxC\0\0\0\0urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0",
        );
        assert!(check_heif(&bytes, false, false).is_err());
        assert!(check_heif(&bytes, false, true).is_ok());
        for bad in [
            b"\0\0\0\x03meta",
            b"\0\0\0\x01meta",
            b"\xff\xff\xff\xffmeta",
        ] {
            assert!(check_heif(bad, false, false).is_err());
        }
    }

    #[test]
    fn gray16_samples_survive_wic_and_single_orientation_bake() {
        // A 2x1 uncompressed BlackIsZero TIFF with orientation 6.
        let entries = [
            (256u16, 4u16, 2u32),
            (257, 4, 1),
            (258, 3, 16),
            (259, 3, 1),
            (262, 3, 1),
            (273, 4, 134),
            (274, 3, 6),
            (277, 3, 1),
            (278, 4, 1),
            (279, 4, 4),
        ];
        let mut file = b"II*\0\x08\0\0\0\x0a\0".to_vec();
        for (tag, kind, value) in entries {
            file.extend_from_slice(&tag.to_le_bytes());
            file.extend_from_slice(&kind.to_le_bytes());
            file.extend_from_slice(&1u32.to_le_bytes());
            file.extend_from_slice(&value.to_le_bytes());
        }
        file.extend_from_slice(&[0, 0, 0, 0, 0xb1, 2, 0xfe, 0xff]);
        let image = decode(&file, "fixture").unwrap().unwrap();
        assert_eq!((image.width, image.height, image.bit_depth), (1, 2, 16));
        assert_eq!(image.meta.tiff_page, Some(TiffPage { index: 0, count: 1 }));
        assert!(!image.is_multipage_tiff());
        let Pixels::U16(data) = image.pixels.as_ref() else {
            panic!("truncated gray TIFF")
        };
        assert_eq!(data, &[689, 689, 689, 65535, 65534, 65534, 65534, 65535]);
        assert!(decode(&file[..12], "truncated").is_err());
    }
}
