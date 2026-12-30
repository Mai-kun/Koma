//! One limited-range SDR policy for advanced export. Keep the source transfer
//! for point grading in encoded RGB. No display profile or HDR conversion.
use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::process::Command;

/// No SDR capability or stream label establishes HDR10 preservation. Keep
/// explicit HDR10 requests unavailable until a separate encoder/container
/// trial proves true Main10 decoded samples, exact static mastering/light
/// metadata in the output bitstream and reliable input dynamic-metadata
/// exclusion. Never silently substitute SDR or another encoder.
pub(super) fn preserve_hdr10_unavailable() -> Result<()> {
    bail!(
        "HDR10: сохранение недоступно. Не подтверждены HEVC Main10, сохранение статических метаданных и отсутствие динамических метаданных."
    )
}

fn check_side_data(video: &Value) -> Result<()> {
    // Fail closed on mastering, content light, Dolby Vision, ICC and other
    // unhandled side data even when the ordinary color tags look like SDR.
    if let Some(list) = video.get("side_data_list") {
        ensure!(
            list.as_array().is_some_and(|s| s.iter().all(|side| {
                matches!(
                    side["side_data_type"].as_str(),
                    Some("Display Matrix" | "CPB properties")
                )
            })),
            "Дополнительные метаданные видео не поддержаны при перекодировании"
        );
    }
    Ok(())
}

struct Sdr {
    matrix: &'static str,
    transfer: &'static str,
}

// FFprobe can expose the system decoder's semi-planar output instead
// of the bitstream parser's planar spelling. Both are 8-bit 4:2:0.
pub(super) fn yuv420(video: &Value) -> bool {
    video["pix_fmt"] == "yuv420p"
        || (cfg!(all(windows, feature = "windows-system-codecs"))
            && video["pix_fmt"] == "nv12"
            && matches!(video["codec_name"].as_str(), Some("h264" | "hevc")))
}

fn policy(video: &Value) -> Result<Sdr> {
    let transfer = match video["color_transfer"].as_str() {
        Some("smpte2084" | "arib-std-b67") => bail!("Для PQ и HLG доступно только копирование"),
        Some("iec61966-2-1") => "iec61966-2-1",
        None | Some("unknown" | "bt709") => "bt709",
        _ => bail!("Неподдерживаемая передаточная функция видео"),
    };
    check_side_data(video)?;
    ensure!(
        matches!(
            video["color_primaries"].as_str(),
            None | Some("unknown" | "bt709")
        ),
        "Перекодирование поддерживает только основные цвета BT.709"
    );
    ensure!(
        (yuv420(video) || video["pix_fmt"] == "yuv444p")
            && matches!(video["color_range"].as_str(), None | Some("unknown" | "tv")),
        "Нужно 8-битное видео YUV 4:2:0 или 4:4:4 с ограниченным диапазоном"
    );
    ensure!(
        video["pix_fmt"] == "yuv444p"
            || matches!(
                video["chroma_location"].as_str(),
                None | Some("unspecified" | "unknown" | "left")
            ),
        "Для YUV 4:2:0 нужна позиция цветности слева"
    );
    // Resolve the playback fallback at source resolution, before resizing.
    let matrix = match video["color_space"].as_str() {
        Some("bt709") => "bt709",
        Some("smpte170m") => "smpte170m",
        None | Some("unknown") => {
            if video["width"].as_u64().unwrap_or_default() >= 1280
                || video["height"].as_u64().unwrap_or_default() > 576
            {
                "bt709"
            } else {
                "smpte170m"
            }
        }
        _ => bail!("Матрица цвета не поддержана при перекодировании"),
    };
    Ok(Sdr { matrix, transfer })
}

pub(super) fn configure(
    cmd: &mut Command,
    video: &Value,
    chain: &mut Vec<String>,
    grade: Vec<String>,
    burn: Vec<String>,
) -> Result<()> {
    let Sdr { matrix, transfer } = policy(video)?;
    let coefficients = if matrix == "bt709" { "bt709" } else { "bt601" };
    if grade.is_empty() {
        chain.push(format!(
            "scale=in_color_matrix={coefficients}:out_color_matrix={coefficients}:in_range=tv:out_range=tv:out_h_chr_pos=0:out_v_chr_pos=128"
        ));
    } else {
        chain.push(format!(
            "scale=in_color_matrix={coefficients}:in_range=tv:out_range=pc:flags=accurate_rnd+full_chroma_int"
        ));
        chain.extend(grade);
        chain.push(format!(
            "scale=out_color_matrix={coefficients}:in_range=pc:out_range=tv:out_h_chr_pos=0:out_v_chr_pos=128"
        ));
    }
    chain.push("format=yuv420p".into());
    chain.extend(burn);
    // CLI codec options alone can leave transfer and primaries unspecified.
    chain.push(format!(
        "setparams=range=tv:colorspace={matrix}:color_primaries=bt709:color_trc={transfer}"
    ));
    cmd.args([
        "-color_range",
        "tv",
        "-colorspace",
        matrix,
        "-color_primaries",
        "bt709",
        "-color_trc",
        transfer,
        "-chroma_sample_location",
        "left",
    ]);
    Ok(())
}

pub(super) fn verify(video: &Value, output: &Value) -> Result<()> {
    let sdr = policy(video)?;
    check_side_data(output)?;
    ensure!(
        yuv420(output),
        "Кодировщик не сохранил формат 8-битного YUV 4:2:0"
    );
    for (field, expected) in [
        ("color_range", "tv"),
        ("color_space", sdr.matrix),
        ("color_transfer", sdr.transfer),
        ("color_primaries", "bt709"),
        ("chroma_location", "left"),
    ] {
        ensure!(
            output[field] == expected,
            "Кодировщик не сохранил параметр цвета {field}={expected}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hdr10_preserve_requires_actual_separate_qualification() {
        let message = preserve_hdr10_unavailable().unwrap_err().to_string();
        assert!(message.contains("HDR10"));
        assert!(message.contains("Main10"));
    }

    #[test]
    fn missing_matrix_uses_source_dimensions_and_srgb_stays_srgb() {
        let mut v = json!({"width":720,"height":576,"pix_fmt":"yuv420p"});
        assert_eq!(policy(&v).unwrap().matrix, "smpte170m");
        v["height"] = json!(577);
        assert_eq!(policy(&v).unwrap().matrix, "bt709");
        v["height"] = json!(512);
        v["width"] = json!(1280);
        v["color_transfer"] = json!("iec61966-2-1");
        assert_eq!(policy(&v).unwrap().matrix, "bt709");
        assert_eq!(policy(&v).unwrap().transfer, "iec61966-2-1");
    }

    #[test]
    fn reject_hdr_wide_sdr_full_range_and_unhandled_side_data() {
        for (key, value) in [
            ("color_transfer", "smpte2084"),
            ("color_transfer", "arib-std-b67"),
            ("color_primaries", "bt2020"),
            ("color_primaries", "smpte432"),
            ("color_range", "pc"),
            ("chroma_location", "center"),
            ("pix_fmt", "yuv420p10le"),
            ("color_space", "bt2020nc"),
            ("color_space", "bt709,negate"),
        ] {
            let mut v = json!({"pix_fmt":"yuv420p","color_transfer":"bt709"});
            v[key] = json!(value);
            assert!(policy(&v).is_err());
        }
        for kind in [
            "Mastering display metadata",
            "Content light level metadata",
            "DOVI configuration record",
        ] {
            let v = json!({"pix_fmt":"yuv420p","side_data_list":[{"side_data_type":kind}]});
            assert!(policy(&v).is_err());
        }
    }

    #[test]
    fn grade_precedes_subtitles_and_checked_encoder_tags() {
        let src = json!({"pix_fmt":"yuv444p","color_space":"bt709"});
        let mut chain = vec!["transpose=clock".to_string()];
        let mut cmd = Command::new("ffmpeg");
        configure(
            &mut cmd,
            &src,
            &mut chain,
            vec!["format=rgb24".into(), "lutrgb".into()],
            vec!["subtitles".into()],
        )
        .unwrap();
        assert!(chain[1].contains("in_color_matrix=bt709"));
        assert!(chain[4].contains("out_color_matrix=bt709"));
        assert_eq!(&chain[5..7], ["format=yuv420p", "subtitles"]);
        assert!(chain[7].starts_with("setparams="));
        let out = json!({"pix_fmt":"yuv420p","color_space":"bt709","color_range":"tv",
            "color_primaries":"bt709","color_transfer":"bt709","chroma_location":"left"});
        verify(&src, &out).unwrap();
        for field in out.as_object().unwrap().keys() {
            let mut missing = out.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(verify(&src, &missing).is_err());
        }
    }

    #[test]
    fn nv12_is_only_a_system_decoder_layout() {
        let mut v = serde_json::json!({"pix_fmt":"nv12", "codec_name":"hevc"});
        assert_eq!(
            yuv420(&v),
            cfg!(all(windows, feature = "windows-system-codecs"))
        );
        v["codec_name"] = "vp9".into();
        assert!(!yuv420(&v));
        v["codec_name"] = "hevc".into();
        v["pix_fmt"] = "p010le".into();
        assert!(!yuv420(&v));
    }
}
