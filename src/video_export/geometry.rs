//! Source-relative geometry. The caller disables autorotation, clears the input
//! display matrix, and converts the final raster to the encoder's chroma layout.
use crate::video_tools::{AspectMode, VideoEdits, combined_quarters};
use anyhow::{Result, bail, ensure};

pub(super) fn plan(
    edits: &VideoEdits,
    width: u32,
    height: u32,
    rotation: f64,
    size: Option<(u32, u32)>,
) -> Result<(Vec<String>, (u32, u32))> {
    ensure!(
        (1..=8192).contains(&width)
            && (1..=8192).contains(&height)
            && width * height <= 7680 * 4320,
        "Размер исходного видео {width}×{height} не поддерживается"
    );
    ensure!(
        rotation.abs() <= 360.0 && (rotation - (rotation / 90.0).round() * 90.0).abs() < 0.01,
        "Поддерживается только поворот на целое число четвертей"
    );
    let turns = combined_quarters(rotation, edits.quarter_turns);
    let mut raster = (width, height);
    let mut filters = Vec::new();
    if edits.crop.is_some() || turns != 0 || edits.flip_h || edits.flip_v {
        // Preserve the phase of left-sited chroma at odd crop edges and when
        // a rotation or reflection changes the direction of subsampling.
        filters.push(
            "scale=in_h_chr_pos=0:in_v_chr_pos=128:flags=accurate_rnd+full_chroma_int".into(),
        );
        filters.push("format=yuv444p".into());
    }
    if let Some(c) = edits.frame_crop(width, height) {
        ensure!(
            c.x0 >= 0.0 && c.x1 <= width as f32 && c.y0 >= 0.0 && c.y1 <= height as f32,
            "Область кадрирования выходит за границы видео"
        );
        // Floor each edge independently, matching the edited PNG snapshot.
        let (x, y, right, bottom) = (c.x0 as u32, c.y0 as u32, c.x1 as u32, c.y1 as u32);
        ensure!(right > x && bottom > y, "Пустая область кадрирования");
        raster = (right - x, bottom - y);
        filters.push(format!("crop={}:{}:{x}:{y}:exact=1", raster.0, raster.1));
    }

    match turns {
        1 => filters.push("transpose=clock".into()),
        2 => filters.extend(["hflip".to_owned(), "vflip".to_owned()]),
        3 => filters.push("transpose=cclock".into()),
        _ => {}
    }
    if turns == 1 || turns == 3 {
        raster = (raster.1, raster.0);
    }
    if edits.flip_h {
        filters.push("hflip".into());
    }
    if edits.flip_v {
        filters.push("vflip".into());
    }

    let (w, h) = size.unwrap_or(raster);
    ensure!(
        (2..=4096).contains(&w)
            && (2..=4096).contains(&h)
            && w.is_multiple_of(2)
            && h.is_multiple_of(2),
        "Размер {w}×{h} не подходит для 4:2:0. Укажите чётные размеры от 2 до 4096"
    );
    if (w, h) != raster {
        // Transpose inverts SAR. Scale compensates for changed resolution
        // using that SAR, with square pixels assumed for missing metadata.
        filters.push("setsar='if(gt(sar,0),sar,1)':max=65535".into());
        filters.push(format!("scale={w}:{h}:flags=lanczos"));
    }
    let dar = match edits.aspect {
        AspectMode::Auto => None,
        AspectMode::W16H9 => Some("16/9"),
        AspectMode::W4H3 => Some("4/3"),
        AspectMode::W21H9 => Some("21/9"),
        AspectMode::Square => Some("1/1"),
        AspectMode::Fill => {
            bail!("Заполнение зависит от окна. Выберите авто или фиксированные пропорции")
        }
    };
    if let Some(dar) = dar {
        filters.push(format!("setdar={dar}:max=65535"));
    }
    Ok((filters, (w, h)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_tools::CropRect;

    #[test]
    fn crop_in_source_axes_then_rotate_and_reflect_in_display_axes() {
        let edits = VideoEdits {
            crop: Some(CropRect::new(
                13.5 / 320.0,
                17.5 / 192.0,
                253.0 / 320.0,
                177.0 / 192.0,
            )),
            quarter_turns: 2,
            flip_h: true,
            ..Default::default()
        };
        let (filters, size) = plan(&edits, 320, 192, -90.0, None).unwrap();
        assert_eq!(size, (160, 240));
        assert_eq!(
            filters[1..],
            [
                "format=yuv444p",
                "crop=240:160:13:17:exact=1",
                "transpose=clock",
                "hflip"
            ]
        );
    }

    #[test]
    fn odd_dimensions_require_explicit_even_resize_before_fixed_aspect() {
        let edits = VideoEdits {
            aspect: AspectMode::W16H9,
            ..Default::default()
        };
        assert!(plan(&edits, 317, 189, 90.0, None).is_err());
        assert!(plan(&edits, 317, 189, 90.0, Some((193, 320))).is_err());
        let (filters, size) = plan(&edits, 317, 189, 90.0, Some((192, 320))).unwrap();
        assert_eq!(size, (192, 320));
        assert!(filters.ends_with(&[
            "scale=192:320:flags=lanczos".into(),
            "setdar=16/9:max=65535".into()
        ]));
    }

    #[test]
    fn cancel_opposite_quarter_turns_and_ignore_viewport() {
        let mut edits = VideoEdits {
            quarter_turns: 1,
            ..Default::default()
        };
        edits.view.adjust(2, 1, -1);
        assert!(plan(&edits, 320, 192, -90.0, None).unwrap().0.is_empty());
        edits.aspect = AspectMode::Fill;
        assert!(plan(&edits, 320, 192, 0.0, None).is_err());
    }

    #[test]
    fn reject_invalid_geometry_before_allocating_frames() {
        let edits = VideoEdits::default();
        for (w, h) in [(0, 100), (u32::MAX, u32::MAX), (8192, 8192)] {
            assert!(plan(&edits, w, h, 0.0, Some((320, 192))).is_err());
        }
        assert!(plan(&edits, 320, 192, 45.0, None).is_err());
        assert!(plan(&edits, 320, 192, f64::NAN, None).is_err());
        let bad_crop = VideoEdits {
            crop: Some(CropRect::new(0.0, 0.0, 0.0001, 1.0)),
            ..edits
        };
        assert!(plan(&bad_crop, 320, 192, 0.0, None).is_err());
    }
}
