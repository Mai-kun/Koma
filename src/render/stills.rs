//! Supplemental still decoders. Existing static formats stay on the zune path.
use super::image_pass::{DecodedImage, MAX_IMAGE_BYTES, Pixels, from_pixels};
use anyhow::{Result, ensure};
use image::codecs::{ico::IcoDecoder, pnm::PnmDecoder, tga::TgaDecoder};
use image::{ColorType, DynamicImage, ImageDecoder};
use std::{io::Cursor, path::Path};

pub(super) fn decode(bytes: &[u8], label: &str) -> Result<Option<DecodedImage>> {
    if bytes.starts_with(b"\0\0\x01\0") {
        // The ICO decoder ranks entries by bit depth, then area. ICO encodes
        // 256 as zero and the embedded image must not exceed that size.
        let decoder = IcoDecoder::new(Cursor::new(bytes))?;
        let (w, h) = decoder.dimensions();
        ensure!(w <= 256 && h <= 256, "Недопустимый размер значка ICO");
        return finish(decoder, label, "ICO", false).map(Some);
    }

    if let [b'P', kind @ b'1'..=b'6', space, ..] = bytes
        && space.is_ascii_whitespace()
        && (*kind <= b'4' || extension(label, "pnm"))
    {
        let decoder = PnmDecoder::new(bytes)?;
        let (w, h) = decoder.dimensions();
        let (format, minimum) = match kind {
            b'4' => ("PBM", u64::from(w.div_ceil(8)) * u64::from(h)),
            b'1' => ("PBM", u64::from(w) * u64::from(h)),
            b'2' | b'3' => ("Netpbm", u64::from(w) * u64::from(h)),
            _ => ("Netpbm", decoder.total_bytes()),
        };
        ensure!(minimum <= bytes.len() as u64, "Неполные данные Netpbm");
        let mut image = finish(decoder, label, format, false)?;
        if format == "PBM" {
            image.bit_depth = 1;
        }
        image.meta.channels = if matches!(kind, b'1' | b'2' | b'4' | b'5') {
            "Gray"
        } else {
            "RGB"
        }
        .into();
        return Ok(Some(image));
    }

    // Original TGA has no magic. Only accept its known image types, with
    // either a TGA suffix or the v2 footer. The decoder applies both origin bits.
    if bytes.len() >= 18
        && matches!(bytes[2], 1..=3 | 9..=11)
        && bytes[1] <= 1
        && (extension(label, "tga") || bytes.ends_with(b"TRUEVISION-XFILE.\0"))
    {
        ensure!(bytes[17] & 0xc0 == 0, "Чересстрочная TGA не поддерживается");
        let decoder = TgaDecoder::new(bytes)?;
        let (w, h) = decoder.dimensions();
        let pixels = u64::from(w) * u64::from(h);
        let stride = u64::from(bytes[16].div_ceil(8));
        // A compressed packet represents at most 128 pixels.
        let minimum = if bytes[2] >= 9 {
            pixels.div_ceil(128) * (1 + stride)
        } else {
            pixels * stride
        };
        ensure!(minimum <= (bytes.len() - 18) as u64, "Неполные данные TGA");
        // A 32-bit file declaring zero attribute bits can contain arbitrary
        // padding in the fourth byte, including zeros throughout.
        return finish(decoder, label, "TGA", bytes[17] & 15 == 0).map(Some);
    }
    Ok(None)
}

fn extension(label: &str, expected: &str) -> bool {
    Path::new(label)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn finish(
    decoder: impl ImageDecoder,
    label: &str,
    format: &str,
    ignore_alpha: bool,
) -> Result<DecodedImage> {
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let wide = matches!(color, ColorType::L16 | ColorType::Rgb16);
    let alpha = color.has_alpha() && !ignore_alpha;
    // Include the decoder's intermediate image when expanding into RGBA.
    let cost = if wide { 8 } else { 4 }
        + if color == ColorType::Rgba8 {
            0
        } else {
            u64::from(color.bytes_per_pixel())
        };
    ensure!(
        w != 0 && h != 0 && u64::from(w) * u64::from(h) <= MAX_IMAGE_BYTES as u64 / cost,
        "Недопустимый размер изображения {w}×{h}"
    );
    let decoded = DynamicImage::from_decoder(decoder)?;
    let pixels = if wide {
        Pixels::U16(decoded.into_rgba16().into_raw())
    } else {
        let mut rgba = decoded.into_rgba8().into_raw();
        if ignore_alpha && color.has_alpha() {
            for value in rgba.iter_mut().skip(3).step_by(4) {
                *value = 255;
            }
        }
        Pixels::U8(rgba)
    };
    from_pixels(label, w, h, pixels, format, alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba(bytes: &[u8], label: &str) -> Vec<u8> {
        decode(bytes, label).unwrap().unwrap().pixels.to_rgba8()
    }

    #[test]
    fn pbm_polarity_and_non_byte_aligned_rows() {
        let white = [255; 4];
        let black = [0, 0, 0, 255];
        let expected = [white, black, white, black, white, black].concat();
        for bytes in [&b"P1\n# test\n3 2\n010\n101\n"[..], b"P4\n3 2\n\x5f\xbf"] {
            assert_eq!(rgba(bytes, "unknown"), expected);
        }
    }

    #[test]
    fn pnm_keeps_low_bits_of_ascii_and_binary_samples() {
        for bytes in [
            &b"P3\n1 1\n65535\n1 258 60001\n"[..],
            b"P6\n1 1\n65535\n\x00\x01\x01\x02\xea\x61",
        ] {
            let image = decode(bytes, "x.pnm").unwrap().unwrap();
            let Pixels::U16(pixels) = image.pixels.as_ref() else {
                panic!("16-bit samples required")
            };
            assert_eq!(&pixels[..], &[1, 258, 60001, 65535]);
        }
    }

    #[test]
    fn tga_origin_alpha_and_rle() {
        let mut tga = [0u8; 18].to_vec();
        tga[2] = 10;
        tga[12..].copy_from_slice(&[2, 0, 2, 0, 32, 8]);
        tga.extend([0x81, 3, 2, 1, 99, 0x81, 6, 5, 4, 33]);
        let expected = [[4, 5, 6, 33], [4, 5, 6, 33], [1, 2, 3, 99], [1, 2, 3, 99]];
        assert_eq!(rgba(&tga, "x.TGA"), expected.concat());
        tga[17] = 0;
        assert_eq!(rgba(&tga, "x.tga")[3], 255);
        assert!(decode(&tga, "x.png").unwrap().is_none());
    }

    #[test]
    fn ico_chooses_largest_at_equal_depth() {
        let mut icon = Vec::new();
        let small = [1u8, 2, 3, 4];
        let large = [5u8, 6, 7, 8].repeat(4);
        use image::codecs::ico::{IcoEncoder, IcoFrame};
        let frame = |data: &[u8], size| {
            IcoFrame::as_png(data, size, size, image::ExtendedColorType::Rgba8).unwrap()
        };
        IcoEncoder::new(&mut icon)
            .encode_images(&[frame(&large, 2), frame(&small, 1)])
            .unwrap();
        assert_eq!(rgba(&icon, "x.ico"), large);
    }

    #[test]
    fn invalid_headers_are_rejected_before_output_allocation() {
        assert!(decode(b"P4\n10000000 80000\n\x03", "x.pbm").is_err());
        assert!(decode(b"P3\n2 2\n0\n", "x.pnm").is_err());
        assert!(decode(b"\0\0\x01\0\x01\0", "x.ico").is_err());
        let mut tga = [0u8; 18];
        tga[2] = 2;
        tga[12..].copy_from_slice(&[255, 255, 255, 255, 24, 0x20]);
        assert!(decode(&tga, "x.tga").is_err());
        assert!(decode(b"\x89PNG\r\n\x1a\n", "x.png").unwrap().is_none());
    }
}
