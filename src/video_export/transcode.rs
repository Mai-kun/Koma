//! Decode on the original timeline. Normalize once at the video origin and
//! keep any initial gap between the in point and the first included frame.
use super::{Control, Encoding, Request, Tools, audio, color, geometry, grade, probe, subtitle};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::process::Command;

fn rotation(video: &Value) -> Result<f64> {
    let Some(matrix) = video["side_data_list"].as_array().and_then(|list| {
        list.iter()
            .find(|row| row["side_data_type"] == "Display Matrix")
    }) else {
        return Ok(0.0);
    };
    // A scalar angle alone loses reflection, nonuniform scaling and skew.
    let values = matrix["displaymatrix"]
        .as_str()
        .context("Нет матрицы поворота")?
        .lines()
        .filter_map(|s| s.split_once(':'))
        .flat_map(|(_, n)| n.split_whitespace())
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        matches!(values.as_slice(), [a,b,0,c,d,0,_,_,1073741824]
        if a==d && b.checked_neg()==Some(*c) &&
            matches!((a.unsigned_abs(),b.unsigned_abs()), (65536,0)|(0,65536))),
        "Поддерживается только стандартный поворот исходного видео"
    );
    matrix["rotation"]
        .as_f64()
        .context("Не удалось прочитать поворот")
}

fn plan(req: &Request, video: &Value, enc: Encoding) -> Result<(Vec<String>, (u32, u32))> {
    let dim = |key: &str| {
        video[key]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .context("Нет размеров видео")
    };
    let (filters, size) = geometry::plan(
        &req.edits,
        dim("width")?,
        dim("height")?,
        rotation(video)?,
        enc.size,
    )?;
    enc.validate(req.container, size)?;
    Ok((filters, size))
}

pub(super) fn configure(
    cmd: &mut Command,
    tools: &Tools,
    req: &Request,
    source: &Value,
    ctl: &Control,
    enc: Encoding,
) -> Result<Option<subtitle::Prepared>> {
    ensure!(
        !req.chapters,
        "Для перекодирования отключите сохранение глав"
    );
    let video = probe::stream(source, req.video, "video")?;
    let (geometry, _) = plan(req, video, enc)?;
    let grade = grade::filters(req.edits.color)?;
    let start = req
        .origin
        .checked_add(req.start)
        .context("Переполнение начала")?;
    let end = req
        .origin
        .checked_add(req.end)
        .context("Переполнение конца")?;
    let mut chain = vec![
        "settb=AVTB".to_string(),
        format!("trim=start_pts={start}:end_pts={end}"),
        format!("setpts=(PTS-({start}))/{}", req.rate),
    ];
    chain.extend(geometry);
    // Display rotation takes an absolute stream specifier. Explicitly remove
    // the source matrix before baking the same orientation as playback.
    cmd.args(["-copyts", "-noautorotate"])
        .arg(format!("-display_rotation:{}", req.video))
        .args([
            "0",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            probe::FORMATS,
            "-i",
        ])
        .arg(&req.source.path);
    let subs = subtitle::prepare(cmd, tools, req, source, ctl)?;
    audio::configure(cmd, tools, req, source, ctl)?;
    let burn = subs.as_ref().map(|s| s.configure(cmd)).unwrap_or_default();
    cmd.args(["-map_metadata", "-1", "-map_chapters", "-1"]);
    color::configure(cmd, video, &mut chain, grade, burn)?;
    cmd.arg("-vf").arg(chain.join(","));
    enc.configure(cmd);
    Ok(subs)
}

pub(super) fn verify(req: &Request, video: &Value, output: &Value, enc: Encoding) -> Result<()> {
    let (_, (w, h)) = plan(req, video, enc)?;
    ensure!(
        output["codec_name"] == enc.encoder.codec()
            && output["width"] == w
            && output["height"] == h
            && rotation(output)? == 0.0,
        "Кодек, размер или поворот результата не соответствует заданию"
    );
    color::verify(video, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn reject_mirror_in_metadata() {
        let matrix = |a: &str| json!({"side_data_list":[{"side_data_type":"Display Matrix","displaymatrix":a,"rotation":90}]});
        assert_eq!(
            rotation(&matrix("0: 0 -65536 0\n1: 65536 0 0\n2: 0 0 1073741824")).unwrap(),
            90.
        );
        assert!(rotation(&matrix("0: 0 -65536 0\n1: -65536 0 0\n2: 0 0 1073741824")).is_err());
    }
}
