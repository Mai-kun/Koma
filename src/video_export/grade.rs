//! Sharpening and point corrections on opaque SDR RGB after geometry, before subtitle burn-in.
//! Match ColorAdjustment::transform_rgb and gfx.rs. The surrounding chain owns
//! the YUV matrix and range conversions. Never apply the display ICC or hooks.
use crate::render::image_edit::ColorAdjustment;
use crate::video_tools::{COLOR_FIELDS, color_field_value};
use anyhow::{Result, ensure};

pub(super) fn filters(c: ColorAdjustment) -> Result<Vec<String>> {
    if c.is_neutral() {
        return Ok(Vec::new());
    }
    ensure!(
        (0..COLOR_FIELDS).all(|i| color_field_value(&c, i).is_finite())
            && (0.0..=2.0).contains(&c.sharpen)
            && (0.25..=4.0).contains(&c.gamma)
            && (-3.0..=3.0).contains(&c.exposure),
        "Недопустимые параметры цветокоррекции"
    );

    let mut chain = Vec::new();
    if c.sharpen > 0.001 {
        // VideoPass::FS_SHARPEN uses a box average, CLAMP_TO_EDGE and
        // an RGBA8 intermediate before point corrections. Match that
        // kernel on the export raster, independent of the window scale.
        let mut kernel = String::from("geq=interpolation=nearest");
        for ch in ["r", "g", "b"] {
            let mut taps = Vec::with_capacity(9);
            for y in ["Y-1", "Y", "Y+1"] {
                for x in ["X-1", "X", "X+1"] {
                    taps.push(format!("{ch}({x},{y})"));
                }
            }
            kernel.push_str(&format!(
                ":{ch}='round(clip({ch}(X,Y)+{}*({ch}(X,Y)-({})/9),0,255))'",
                c.sharpen,
                taps.join("+")
            ));
        }
        chain.extend(["format=gbrp".into(), kernel]);
    }
    if !c.has_point_ops() {
        return Ok(chain);
    }
    let slope = c.exposure.exp2() * c.contrast;
    let offset = c.brightness;
    let gain = [
        1.0 + 0.25 * c.temperature,
        1.0 - 0.25 * c.tint,
        1.0 - 0.25 * c.temperature,
    ];
    let exponent = c.gamma.recip();
    let channels = ["r", "g", "b"];
    if c.saturation == 1.0
        && c.shadows == 0.0
        && c.highlights == 0.0
        && c.filter == 0.0
        && c.vignette == 0.0
    {
        // Independent channel transformations need only three 256-entry tables.
        let lut = channels
            .iter()
            .zip(gain)
            .map(|(ch, k)| {
                format!("{ch}='round(255*pow(max(0,(val/255*{slope}+({offset}))*{k}),{exponent}))'")
            })
            .collect::<Vec<_>>()
            .join(":");
        chain.extend(["format=rgb24".into(), format!("lutrgb={lut}")]);
        return Ok(chain);
    }

    // geq evaluates each plane separately. Only sepia needs all three
    // corrected channels. Preserve the lower gamma clamp and round only once.
    let masked = c.shadows != 0.0 || c.highlights != 0.0;
    let luma = masked || c.saturation != 1.0;
    let mut setup = String::new();
    let raw = channels.map(|ch| format!("({ch}(X,Y)/255*{slope}+({offset}))"));
    if luma {
        for (i, value) in raw.iter().enumerate() {
            setup.push_str(&format!("st({i},{value});"));
        }
        setup.push_str("st(3,ld(0)*0.2126+ld(1)*0.7152+ld(2)*0.0722);");
    }
    if masked {
        setup.push_str("st(4,clip(ld(3),0,1));");
        let mut factors = Vec::new();
        if c.shadows != 0.0 {
            factors.push(format!("(1+0.75*({})*(1-ld(4))^2)", c.shadows));
        }
        if c.highlights != 0.0 {
            factors.push(format!("(1+0.75*({})*ld(4)^2)", c.highlights));
        }
        setup.push_str(&format!("st(5,{});", factors.join("*")));
    }
    let corrected = |i: usize| {
        let mut value = if c.saturation != 1.0 {
            format!("(ld(3)+(ld({i})-ld(3))*{})", c.saturation)
        } else if luma {
            format!("ld({i})")
        } else {
            raw[i].clone()
        };
        if masked {
            value.push_str("*ld(5)");
        }
        if gain[i] != 1.0 {
            value.push_str(&format!("*{}", gain[i]));
        }
        if exponent != 1.0 {
            value = format!("pow(max(0,{value}),{exponent})");
        } else if c.filter != 0.0 {
            // At gamma one, negative inputs can still affect the other
            // channels via sepia. Preserve the existing geq clamp.
            value = format!("max(0,{value})");
        }
        value
    };
    if c.filter != 0.0 {
        for i in 0..3 {
            setup.push_str(&format!("st({i},{});", corrected(i)));
        }
    }
    let mut geq = String::from("geq=interpolation=nearest");
    let sepia = [
        [0.393, 0.769, 0.189],
        [0.349, 0.686, 0.168],
        [0.272, 0.534, 0.131],
    ];
    for (i, (ch, [r, g, b])) in channels.iter().zip(sepia).enumerate() {
        let mut value = if c.filter == 0.0 {
            corrected(i)
        } else {
            let mix = format!("ld(0)*{r}+ld(1)*{g}+ld(2)*{b}");
            format!("(ld({i})+({mix}-ld({i}))*{})", c.filter)
        };
        if c.vignette != 0.0 {
            value.push_str(&format!(
                "*(1+({})*((2*X+1-W)^2+(2*Y+1-H)^2)/(W^2+H^2))",
                c.vignette
            ));
        }
        geq.push_str(&format!(":{ch}='{setup}round(clip({value},0,1)*255)'"));
    }
    if chain.is_empty() {
        chain.push("format=gbrp".into());
    }
    chain.push(geq);
    Ok(chain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_export::{Control, Tools, process};

    #[test]
    fn neutral_bypasses_rgb_and_unsupported_edits_fail_closed() {
        let neutral = ColorAdjustment::default();
        assert!(filters(neutral).unwrap().is_empty());
        let sharp = ColorAdjustment {
            sharpen: 1.0,
            ..neutral
        };
        assert_eq!(filters(sharp).unwrap().len(), 2);
        let combo = filters(ColorAdjustment {
            contrast: 0.8,
            ..sharp
        })
        .unwrap();
        assert!(combo[1].starts_with("geq="));
        assert!(combo[3].starts_with("lutrgb="));
        assert!(
            filters(ColorAdjustment {
                sharpen: 2.1,
                ..neutral
            })
            .is_err()
        );
        assert!(
            filters(ColorAdjustment {
                filter: f32::NAN,
                ..neutral
            })
            .is_err()
        );
        assert!(
            filters(ColorAdjustment {
                gamma: 0.,
                ..neutral
            })
            .is_err()
        );
    }

    // Independent 8-bit reference including edge taps and intermediate rounding.
    fn sharpened(input: &[u8], i: usize, k: f32) -> [u8; 3] {
        let x = (i % 128) as i32;
        let y = (i / 128) as i32;
        std::array::from_fn(|ch| {
            let mut sum = 0u32;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let ix = (x + dx).clamp(0, 127) as usize;
                    let iy = (y + dy).clamp(0, 79) as usize;
                    sum += u32::from(input[3 * (128 * iy + ix) + ch]);
                }
            }
            let center = f32::from(input[3 * i + ch]);
            (center + k * (center - sum as f32 / 9.)).round() as u8
        })
    }

    #[test]
    #[ignore = "requires FFmpeg lavfi, lutrgb, geq and rawvideo"]
    fn rgb_filters_match_point_math() -> Result<()> {
        let tools = Tools::locate()?;
        let frame = |vf: &str| {
            let mut cmd = tools.ffmpeg();
            cmd.args([
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "testsrc=s=128x80",
                "-vf",
                vf,
                "-pix_fmt",
                "rgb24",
                "-frames:v",
                "1",
                "-threads",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
            process::capture(
                &mut cmd,
                &Control::default(),
                128 * 80 * 3,
                std::time::Duration::from_secs(10),
            )
        };
        let input = frame("null")?;
        assert_eq!(input.len(), 128 * 80 * 3);
        let simple = ColorAdjustment {
            brightness: -0.12,
            contrast: 0.82,
            exposure: 0.95,
            gamma: 2.1,
            temperature: 0.47,
            tint: -0.62,
            ..Default::default()
        };
        let combined = ColorAdjustment {
            saturation: 2.8,
            shadows: 0.55,
            highlights: -0.8,
            filter: 0.64,
            vignette: -0.6,
            ..simple
        };
        for c in [
            simple,
            combined,
            ColorAdjustment {
                sharpen: 0.8,
                ..Default::default()
            },
            ColorAdjustment {
                sharpen: 2.0,
                ..Default::default()
            },
            ColorAdjustment {
                sharpen: 0.4,
                contrast: 0.6,
                ..Default::default()
            },
            ColorAdjustment {
                sharpen: 1.0,
                saturation: 0.8,
                ..Default::default()
            },
            ColorAdjustment {
                saturation: 2.8,
                ..Default::default()
            },
            ColorAdjustment {
                highlights: -0.5,
                ..simple
            },
            ColorAdjustment {
                shadows: 0.32,
                vignette: -0.65,
                ..Default::default()
            },
            ColorAdjustment {
                vignette: 0.5,
                ..Default::default()
            },
            ColorAdjustment {
                filter: 0.64,
                ..Default::default()
            },
        ] {
            let output = frame(&filters(c)?.join(","))?;
            assert_eq!(output.len(), input.len());
            let mut max_error = 0;
            for (i, rgb) in input.as_chunks::<3>().0.iter().enumerate() {
                let v =
                    c.vignette_factor((i % 128) as f32 + 0.5, (i / 128) as f32 + 0.5, 128., 80.);
                let rgb = if c.sharpen > 0.001 {
                    sharpened(&input, i, c.sharpen)
                } else {
                    *rgb
                };
                let reference = c.transform_rgb(rgb.map(|x| f32::from(x) / 255.), v);
                for (j, value) in reference.into_iter().enumerate() {
                    max_error =
                        max_error.max(output[3 * i + j].abs_diff((255. * value).round() as u8));
                }
            }
            eprintln!("RGB {c:?} max error {max_error} codes");
            assert!(max_error <= 2);
        }
        Ok(())
    }
}
