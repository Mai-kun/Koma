//! Лёгкий парсер EXIF-метаданных изображений (только std, без зависимостей).
//!
//! Поддержка: TIFF, JPEG (APP1-сегмент «Exif\0\0»), PNG, WebP и JPEG XL.
//! Извлекаются популярные теги съёмки: камера, объектив,
//! выдержка, диафрагма, ISO, фокусное расстояние, дата съёмки. Любой мусор
//! возвращает пустой список — метаданные опциональны, ошибки не фатальны.
//!
//! Вызывается ТОЛЬКО из рабочего потока декодирования (инвариант №3).

/// Распознанные EXIF-теги (подпись на русском → значение).
pub type ExifTags = Vec<(String, String)>;

/// Десятичные GPS-координаты (широта/долгота, север/восток положительны).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpsCoords {
    pub lat: f64,
    pub lon: f64,
    /// Высота над уровнем моря, метры (None — тег отсутствует).
    pub altitude: Option<f64>,
}

pub(crate) fn is_tiff(bytes: &[u8]) -> bool {
    bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")
}

// Use the same container as the pixel decoder, even for renamed files.
fn raster_exif(bytes: &[u8]) -> Option<&[u8]> {
    if is_tiff(bytes) {
        return Some(bytes);
    }
    jpeg_exif_blob(bytes)
        .or_else(|| png_exif_blob(bytes))
        .or_else(|| webp_exif_blob(bytes))
}

pub fn parse(bytes: &[u8], _ext: &str) -> ExifTags {
    raster_exif(bytes)
        .or_else(|| jxl_exif_blob(bytes))
        .map(tiff_tags)
        .unwrap_or_default()
}

/// JPEG XL uses its own codestream orientation, already applied by jxl-oxide.
pub(crate) fn orientation(bytes: &[u8]) -> Option<u16> {
    let tiff = raster_exif(bytes)?;
    let (entries, little) = primary_ifd(tiff)?;
    let entry = entries
        .into_iter()
        .find(|e| e.tag == 0x0112 && e.type_ == 3 && e.count == 1)?;
    let value = u16_from([entry.raw[0], entry.raw[1]], little);
    (1..=8).contains(&value).then_some(value)
}

#[cfg(any(windows, test))]
pub(crate) const MAX_TIFF_PAGES: u32 = 4096;

/// Read only classic TIFF top-level directory headers (not raster data or
/// nested EXIF/SubIFDs). Bound the chain and reject cycles/truncation before
/// invoking WIC. The decoder's count must match this chain so page orientation
/// cannot silently come from a different IFD.
#[cfg(any(windows, test))]
pub(crate) fn tiff_page_info(tiff: &[u8], index: u32) -> Option<(u32, Option<u16>)> {
    if !is_tiff(tiff) || index >= MAX_TIFF_PAGES {
        return None;
    }
    let little = tiff.starts_with(b"II");
    let mut off = u32_at(tiff, 4, little)? as usize;
    let mut visited = std::collections::HashSet::new();
    let mut count = 0;
    let mut orientation = None;
    while off != 0 {
        if off < 8 || count >= MAX_TIFF_PAGES || !visited.insert(off) {
            return None;
        }
        let n = usize::from(u16_at(tiff, off, little)?);
        let start = off.checked_add(2)?;
        let end = start.checked_add(n.checked_mul(12)?)?;
        let entries = tiff.get(start..end)?;
        if count == index {
            orientation = entries.as_chunks::<12>().0.iter().find_map(|rec| {
                if u16_from([rec[0], rec[1]], little) == 0x0112
                    && u16_from([rec[2], rec[3]], little) == 3
                    && u32_from([rec[4], rec[5], rec[6], rec[7]], little) == 1
                {
                    let value = u16_from([rec[8], rec[9]], little);
                    (1..=8).contains(&value).then_some(value)
                } else {
                    None
                }
            });
        }
        off = u32_at(tiff, end, little)? as usize;
        count += 1;
    }
    (index < count).then_some((count, orientation))
}

/// Десятичные GPS-координаты из разобранных тегов (значение тега
/// «Координаты» — «55.755800, 37.617300, 150 м»; парсится обратно,
/// чтобы UI не носил параллельную структуру).
pub fn gps_coords(tags: &ExifTags) -> Option<GpsCoords> {
    let raw = tags
        .iter()
        .find(|(l, _)| l == "Координаты")
        .map(|(_, v)| v.as_str())?;
    let mut parts = raw.split(',');
    let lat = parts.next()?.trim().parse().ok()?;
    let lon = parts.next()?.trim().parse().ok()?;
    let altitude = parts
        .next()
        .and_then(|s| s.trim().strip_suffix(" м"))
        .and_then(|s| s.trim().parse().ok());
    Some(GpsCoords { lat, lon, altitude })
}

/// DMS (градусы/минуты/секунды, RATIONAL) → десятичные градусы.
fn dms_to_deg(parts: [(u32, u32); 3], sign: f64) -> Option<f64> {
    let d = parts[0].0 as f64 / parts[0].1 as f64;
    let m = parts[1].0 as f64 / parts[1].1 as f64;
    let s = parts[2].0 as f64 / parts[2].1 as f64;
    if !d.is_finite() || !m.is_finite() || !s.is_finite() {
        return None;
    }
    Some(sign * (d + m / 60.0 + s / 3600.0))
}

/// Выдержка: «1/250 с» для дробных (быстрее секунды), красивые секунды для
/// длинных — «2.5 с» с дробью, «2 с» целые.
fn fmt_exposure_time(num: u32, den: u32) -> String {
    if den == 0 || num == 0 {
        return "неизвестно".to_string();
    }
    let v = num as f64 / den as f64;
    if v < 1.0 {
        format!("1/{} с", (den as f64 / num as f64).round())
    } else if den == 1 {
        format!("{num} с")
    } else {
        format!("{v:.1} с")
    }
}

/// Экспокоррекция со знаком: «+0.3 EV» / «−1.0 EV».
fn fmt_exposure_bias(num: i32, den: i32) -> String {
    if den == 0 {
        return "неизвестно".to_string();
    }
    format!("{:+.1} EV", num as f64 / den as f64)
}

/// Найти TIFF-блоб EXIF в JPEG: сканируем сегменты до SOS.
fn jpeg_exif_blob(bytes: &[u8]) -> Option<&[u8]> {
    // SOI + минимум данных на первый маркер.
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut rest = &bytes[2..];
    loop {
        rest = rest.strip_prefix(&[0xff])?;
        while let Some(next) = rest.strip_prefix(&[0xff]) {
            rest = next;
        }
        let (&marker, payload) = rest.split_first()?;
        rest = payload;
        match marker {
            0x00 | 0xda | 0xd9 => return None,
            0x01 | 0xD0..=0xD7 => continue,
            _ => {}
        }
        let len = u16_at(payload, 0, false)? as usize;
        let data = payload.get(2..len)?;
        // XMP can occupy another APP1 before the EXIF segment.
        if marker == 0xe1
            && let Some(tiff) = data.strip_prefix(b"Exif\0\0")
        {
            return Some(tiff);
        }
        rest = &payload[len..];
    }
}

/// Найти TIFF-блоб EXIF в PNG: чанк `eXIf` (данные целиком — TIFF).
fn png_exif_blob(bytes: &[u8]) -> Option<&[u8]> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return None;
    }
    let mut i = SIGNATURE.len();
    loop {
        let hdr = bytes.get(i..i + 8)?;
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let kind = &hdr[4..8];
        let data = bytes.get(i + 8..i + 8 + len)?;
        if kind == b"eXIf" {
            return Some(data);
        }
        if kind == b"IEND" {
            return None;
        }
        i += 8 + len + 4; // заголовок + данные + CRC
    }
}

/// Найти TIFF-блоб EXIF в WebP: RIFF-контейнер, чанк `EXIF`
/// (данные целиком — TIFF; little-endian длины, выравнивание чанков 2 байта).
fn webp_exif_blob(bytes: &[u8]) -> Option<&[u8]> {
    // RIFF....WEBPVP8 ...
    if bytes.len() < 16 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let riff_len = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let end = 8usize.checked_add(riff_len)?;
    let bytes = bytes.get(..end)?;
    let mut i = 12usize;
    while i + 8 <= end {
        let kind = &bytes[i..i + 4];
        let len =
            u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        let data = bytes.get(i + 8..i + 8 + len)?;
        if kind == b"EXIF" {
            // Редкий вариант с префиксом «Exif\0\0» (как в JPEG APP1).
            return Some(data.strip_prefix(b"Exif\0\0").unwrap_or(data));
        }
        // Чанки выровнены на 2 байта: нечётная длина дополняется байтом.
        i += 8 + len + (len & 1);
    }
    None
}

/// Найти TIFF-блоб EXIF в JPEG XL: бокс-контейнер (ISOBMFF-подобный).
/// Сигнатура `\0\0\0\x0C JXL \r\n\x87\n`, дальше боксы «размер (u32 BE) +
/// тип»; `Exif` содержит 4-байтный префикс выравнивания и TIFF-блоб.
/// Lossless JXL (без контейнера) EXIF не несёт — None.
fn jxl_exif_blob(bytes: &[u8]) -> Option<&[u8]> {
    const SIG: &[u8] = &[0, 0, 0, 0xC, b'J', b'X', b'L', b' ', 0xD, 0xA, 0x87, 0xA];
    let mut rest = bytes.strip_prefix(SIG)?;
    while !rest.is_empty() {
        let kind = rest.get(4..8)?;
        let (header, size) = match u32_at(rest, 0, false)? {
            0 => (8, rest.len()),
            1 => (
                16,
                usize::try_from(u64::from_be_bytes(rest.get(8..16)?.try_into().ok()?)).ok()?,
            ),
            n => (8, n as usize),
        };
        let payload = rest.get(header..size)?;
        if kind == b"Exif" {
            let offset = u32_at(payload, 0, false)? as usize;
            return payload.get(4..)?.get(offset..);
        }
        rest = &rest[size..];
    }
    None
}

fn primary_ifd(tiff: &[u8]) -> Option<(Vec<IfdEntry>, bool)> {
    let little = match tiff.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return None,
    };
    if u16_at(tiff, 2, little)? != 42 {
        return None;
    }
    let off = u32_at(tiff, 4, little)? as usize;
    Some((ifd_entries(tiff, off, little)?.0, little))
}

/// Разобрать TIFF-блоб (IFD0 + SubIFD Exif) в список подписанных тегов.
fn tiff_tags(tiff: &[u8]) -> ExifTags {
    let Some((entries, little)) = primary_ifd(tiff) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    // IFD0: камера/объектив/дата + ссылки на Exif SubIFD и GPS IFD.
    let mut exif_sub = None;
    let mut gps_sub = None;
    for e in entries {
        match e.tag {
            0x010F => push_str(&mut out, "Камера", tiff, e, little, str::to_owned),
            0x0110 => push_str(&mut out, "Модель камеры", tiff, e, little, str::to_owned),
            0xA433 => push_str(
                &mut out,
                "Производитель объектива",
                tiff,
                e,
                little,
                str::to_owned,
            ),
            0xA434 => push_str(&mut out, "Объектив", tiff, e, little, str::to_owned),
            0x0132 => push_str(&mut out, "Дата изменения", tiff, e, little, str::to_owned),
            0x8769 => exif_sub = ifd_value_u32(tiff, e, little),
            0x8825 => gps_sub = ifd_value_u32(tiff, e, little),
            _ => {}
        }
    }
    // Exif SubIFD: выдержка/диафрагма/ISO/фокус/экспокоррекция/вспышка/ББ/
    // цветовое пространство/дата съёмки/фокус 35 мм.
    if let Some(off) = exif_sub
        && let Some((entries, _)) = ifd_entries(tiff, off as usize, little)
    {
        for e in entries {
            match e.tag {
                0x829A => push_rational(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |sec| fmt_exposure_time(sec.0, sec.1),
                    "Выдержка",
                ),
                0x829D => push_rational(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |f| format!("f/{:.1}", f.0 as f64 / f.1 as f64),
                    "Диафрагма",
                ),
                0x8827 => push_int(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |v| format!("ISO {v}"),
                    "Чувствительность",
                ),
                0x920A => push_rational(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |mm| format!("{:.0} мм", mm.0 as f64 / mm.1 as f64),
                    "Фокусное расстояние",
                ),
                0xA405 => push_rational(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |mm| format!("{:.0} мм (эквив. 35 мм)", mm.0 as f64 / mm.1 as f64),
                    "Фокусное расстояние",
                ),
                0x9204 => push_srational(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |ev| {
                        // Экспокоррекция: −3…+3 EV, обычно шаг 1/3.
                        fmt_exposure_bias(ev.0, ev.1)
                    },
                    "Экспокоррекция",
                ),
                0x9209 => push_int(&mut out, tiff, e, little, flash_desc, "Вспышка"),
                0xA403 => push_int(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |v| match v {
                        1 => "ручной".to_string(),
                        _ => "авто".to_string(),
                    },
                    "Баланс белого",
                ),
                0xA001 => push_int(
                    &mut out,
                    tiff,
                    e,
                    little,
                    |v| match v {
                        1 => "sRGB".to_string(),
                        2 => "Adobe RGB".to_string(),
                        _ => "не задано".to_string(),
                    },
                    "Цветовое пространство",
                ),
                0x9003 => push_str(&mut out, "Дата съёмки", tiff, e, little, str::to_owned),
                _ => {}
            }
        }
    }
    // GPS IFD: широта/долгота (DMS RATIONAL) + ссылки сторон + высота.
    if let Some(off) = gps_sub
        && let Some(coords) = gps_tags(tiff, off as usize, little)
    {
        let alt = coords
            .altitude
            .map(|a| format!(", {:.0} м", a))
            .unwrap_or_default();
        push(
            &mut out,
            "Координаты",
            format!("{:.6}, {:.6}{alt}", coords.lat, coords.lon),
        );
    }
    out
}

/// GPS IFD: десятичные координаты из DMS-тегов (2 широта, 4 долгота,
/// ссылки N/S/E/W — 1/3, высота — 5/6, RATIONAL).
fn gps_tags(tiff: &[u8], off: usize, little: bool) -> Option<GpsCoords> {
    let (entries, _) = ifd_entries(tiff, off, little)?;
    let mut lat_ref = b'N';
    let mut lon_ref = b'E';
    let mut alt_below = false;
    let mut lat = None;
    let mut lon = None;
    let mut alt = None;
    for e in &entries {
        match e.tag {
            0x0001 => {
                if let Some(s) = value_string(tiff, *e, little) {
                    lat_ref = s.as_bytes().first().copied().unwrap_or(b'N');
                }
            }
            0x0003 => {
                if let Some(s) = value_string(tiff, *e, little) {
                    lon_ref = s.as_bytes().first().copied().unwrap_or(b'E');
                }
            }
            0x0005 => {
                // GPSAltitudeRef: 0 — выше уровня моря, 1 — ниже.
                alt_below = e.raw.first().is_some_and(|&b| b == 1);
            }
            0x0002 => lat = dms_triplet(tiff, *e, little),
            0x0004 => lon = dms_triplet(tiff, *e, little),
            0x0006 => {
                if let Some(off_v) = e.value_offset(little)
                    && let (Some(num), Some(den)) =
                        (u32_at(tiff, off_v, little), u32_at(tiff, off_v + 4, little))
                    && den > 0
                {
                    let sign = if alt_below { -1.0 } else { 1.0 };
                    alt = Some(sign * num as f64 / den as f64);
                }
            }
            _ => {}
        }
    }
    let lat_sign = if lat_ref == b'S' { -1.0 } else { 1.0 };
    let lon_sign = if lon_ref == b'W' { -1.0 } else { 1.0 };
    Some(GpsCoords {
        lat: dms_to_deg(lat?, lat_sign)?,
        lon: dms_to_deg(lon?, lon_sign)?,
        altitude: alt,
    })
}

/// Тег GPS-координаты: 3 RATIONAL (градусы/минуты/секунды).
fn dms_triplet(tiff: &[u8], e: IfdEntry, little: bool) -> Option<[(u32, u32); 3]> {
    if e.type_ != 5 || e.count != 3 {
        return None;
    }
    let off = u32_from(e.raw, little) as usize;
    let mut parts = [(0u32, 1u32); 3];
    for (i, part) in parts.iter_mut().enumerate() {
        let p = off + i * 8;
        part.0 = u32_at(tiff, p, little)?;
        part.1 = u32_at(tiff, p + 4, little)?;
    }
    Some(parts)
}

/// Человекочитаемое описание тега Flash (0x9209) по битам спецификации.
fn flash_desc(v: u64) -> String {
    let fired = v & 0x1 == 1;
    let mode = match (v >> 3) & 0x3 {
        1 => ", принудительная",
        2 => ", запрет",
        3 => ", авто",
        _ => "",
    };
    let red_eye = (v >> 6) & 0x1 == 1;
    let missing = v & 0x20 != 0; // бит 5: вспышка не сработала
    if missing {
        "не сработала".to_string()
    } else if fired {
        let mut s = format!("сработала{mode}");
        if red_eye {
            s.push_str(", подавление красных глаз");
        }
        s
    } else {
        "не сработала".to_string()
    }
}

/// Оставить только непустые значения с дедупликацией подписей.
fn push(out: &mut ExifTags, label: &str, value: String) {
    let value = value.trim().to_string();
    if !value.is_empty() && !out.iter().any(|(l, _)| l == label) {
        out.push((label.to_string(), value));
    }
}

fn push_str(
    out: &mut ExifTags,
    label: &str,
    tiff: &[u8],
    e: IfdEntry,
    little: bool,
    fmt: impl Fn(&str) -> String,
) {
    // ASCII: строка лежит по смещению (или инлайн при count <= 4).
    let Some(value) = value_string(tiff, e, little) else {
        return;
    };
    push(out, label, fmt(&value));
}

fn push_int(
    out: &mut ExifTags,
    tiff: &[u8],
    e: IfdEntry,
    little: bool,
    fmt: impl Fn(u64) -> String,
    label: &str,
) {
    if let Some(v) = ifd_value_u32(tiff, e, little).map(u64::from) {
        push(out, label, fmt(v));
    }
}

fn push_rational(
    out: &mut ExifTags,
    tiff: &[u8],
    e: IfdEntry,
    little: bool,
    fmt: impl Fn((u32, u32)) -> String,
    label: &str,
) {
    // RATIONAL: два LONG — числитель и знаменатель, по смещению значения.
    let Some(off) = e.value_offset(little) else {
        return;
    };
    let (Some(num), Some(den)) = (u32_at(tiff, off, little), u32_at(tiff, off + 4, little)) else {
        return;
    };
    if den > 0 {
        push(out, label, fmt((num, den)));
    }
}

fn push_srational(
    out: &mut ExifTags,
    tiff: &[u8],
    e: IfdEntry,
    little: bool,
    fmt: impl Fn((i32, i32)) -> String,
    label: &str,
) {
    // SRATIONAL: два LONG в дополнительном коде — числитель и знаменатель.
    let Some(off) = e.value_offset(little) else {
        return;
    };
    let num = i32::from_be_bytes(u32_at(tiff, off, little).unwrap_or(0).to_be_bytes());
    let den = i32::from_be_bytes(u32_at(tiff, off + 4, little).unwrap_or(0).to_be_bytes());
    if den > 0 {
        push(out, label, fmt((num, den)));
    }
}

/// Описание записи IFD.
#[derive(Clone, Copy)]
struct IfdEntry {
    tag: u16,
    /// Код типа TIFF (2 ASCII, 3 SHORT, 4 LONG, 5 RATIONAL, …).
    type_: u16,
    count: u32,
    /// Поле «value/offset» как есть (4 байта, порядок байт контейнера).
    raw: [u8; 4],
}

impl IfdEntry {
    /// Размер одного значения типа в байтах.
    fn type_size(self) -> u32 {
        match self.type_ {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => 0,
        }
    }

    /// Смещение значения: инлайн в поле, если влезает в 4 байта.
    fn value_offset(self, little: bool) -> Option<usize> {
        let size = self.type_size().checked_mul(self.count)?;
        if size <= 4 {
            None // значение инлайн — читается из raw напрямую
        } else {
            Some(u32_from(self.raw, little) as usize)
        }
    }
}

/// Значение ASCII-строки записи (инлайн или по смещению) до первого NUL.
fn value_string(tiff: &[u8], e: IfdEntry, little: bool) -> Option<String> {
    if e.type_ != 2 || !(1..=4096).contains(&e.count) {
        return None;
    }
    let size = e.count as usize;
    let bytes: &[u8] = if size <= 4 {
        // Инлайн: первые size байт поля value самой записи (copy — запись
        // передана по значению, ссылаться на неё нельзя).
        &e.raw[..size.min(4)]
    } else {
        let off = u32_from(e.raw, little) as usize;
        tiff.get(off..off + size)?
    };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// Прочитать записи IFD по смещению: (записи, смещение следующего IFD).
fn ifd_entries(tiff: &[u8], off: usize, little: bool) -> Option<(Vec<IfdEntry>, Option<u32>)> {
    let n = u16_at(tiff, off, little)? as usize;
    let mut p = off.checked_add(2)?;
    tiff.get(p..)?.get(..n * 12)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let rec = tiff.get(p..p + 12)?;
        out.push(IfdEntry {
            tag: u16_from([rec[0], rec[1]], little),
            type_: u16_from([rec[2], rec[3]], little),
            count: u32_from([rec[4], rec[5], rec[6], rec[7]], little),
            raw: [rec[8], rec[9], rec[10], rec[11]],
        });
        p += 12;
    }
    let next = u32_at(tiff, p, little);
    Some((out, next))
}

/// Первое значение записи как u32 (инлайн SHORT/LONG или по смещению LONG).
fn ifd_value_u32(tiff: &[u8], e: IfdEntry, little: bool) -> Option<u32> {
    if e.count == 0 || !matches!(e.type_, 3 | 4) {
        return None;
    }
    let size = e.count.checked_mul(e.type_size())? as usize;
    let data = if size <= 4 {
        &e.raw[..size]
    } else {
        let off = u32_from(e.raw, little) as usize;
        tiff.get(off..)?.get(..size)?
    };
    match e.type_ {
        3 => u16_at(data, 0, little).map(u32::from),
        _ => u32_at(data, 0, little),
    }
}

fn u16_at(bytes: &[u8], off: usize, little: bool) -> Option<u16> {
    let b = bytes.get(off..)?.get(..2)?;
    Some(u16_from([b[0], b[1]], little))
}

fn u16_from(b: [u8; 2], little: bool) -> u16 {
    if little {
        u16::from_le_bytes(b)
    } else {
        u16::from_be_bytes(b)
    }
}

fn u32_at(bytes: &[u8], off: usize, little: bool) -> Option<u32> {
    let b = bytes.get(off..)?.get(..4)?;
    Some(u32_from([b[0], b[1], b[2], b[3]], little))
}

fn u32_from(b: [u8; 4], little: bool) -> u32 {
    if little {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    }
}

/// Имя встроенного ICC-профиля (чанк `desc` / `mluc` ICC-блоба). Вызывается
/// ТОЛЬКО из рабочего потока (байты уже в памяти). Без профиля/имени — None.
pub fn icc_profile_name(icc: &[u8]) -> Option<String> {
    // Заголовок ICC: 128 байт, счётчик тегов u32 BE на 128, записи по 12 байт
    // (сигнатура 4 + смещение 4 + размер 4).
    let count = u32_at(icc, 128, false)? as usize;
    let table = icc.get(132..)?.get(..count.checked_mul(12)?)?;
    for tag in table.as_chunks::<12>().0 {
        // "desc" is the profile description tag. Its payload type changes
        // from textDescriptionType (v2) to multiLocalizedUnicodeType (v4).
        if &tag[..4] != b"desc" {
            continue;
        }
        let off = u32_at(tag, 4, false)? as usize;
        let size = u32_at(tag, 8, false)? as usize;
        let body = icc.get(off..)?.get(..size)?;
        let count = u32_at(body, 8, false)? as usize;
        let name = match body.get(..4)? {
            b"desc" if (1..=4096).contains(&count) => {
                let raw = body.get(12..)?.get(..count)?;
                String::from_utf8_lossy(raw.strip_suffix(&[0]).unwrap_or(raw)).into_owned()
            }
            b"mluc" if count > 0 && u32_at(body, 12, false)? == 12 => {
                let records = body.get(16..)?.get(..count.checked_mul(12)?)?;
                let size = u32_at(records, 4, false)? as usize;
                let start = u32_at(records, 8, false)? as usize;
                if size > 8192 || !size.is_multiple_of(2) || start < 16 + records.len() {
                    return None;
                }
                let raw = body.get(start..)?.get(..size)?;
                let units: Vec<_> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes(*c))
                    .collect();
                String::from_utf16_lossy(&units)
            }
            _ => continue,
        };
        let name = name.trim_end_matches('\0').trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_tiff_ifd_orientation_and_count_are_bounded() {
        // Header, orientation 1 in IFD0, orientation 8 in IFD1 (big endian).
        let mut bytes = b"MM\0*\0\0\0\x08".to_vec();
        for (next, orient) in [(26u32, 1u16), (0, 8)] {
            bytes.extend_from_slice(&1u16.to_be_bytes());
            bytes.extend_from_slice(&0x0112u16.to_be_bytes());
            bytes.extend_from_slice(&3u16.to_be_bytes());
            bytes.extend_from_slice(&1u32.to_be_bytes());
            bytes.extend_from_slice(&orient.to_be_bytes());
            bytes.extend_from_slice(&[0, 0]);
            bytes.extend_from_slice(&next.to_be_bytes());
        }
        assert_eq!(tiff_page_info(&bytes, 0), Some((2, Some(1))));
        assert_eq!(tiff_page_info(&bytes, 1), Some((2, Some(8))));
        assert_eq!(tiff_page_info(&bytes, 2), None);
        assert_eq!(tiff_page_info(&bytes[..bytes.len() - 1], 0), None);

        fn empty_ifds(count: u32) -> Vec<u8> {
            let mut data = b"II*\0\x08\0\0\0".to_vec();
            for i in 0..count {
                data.extend_from_slice(&[0, 0]); // structural IFD header
                let next = if i + 1 == count { 0 } else { 8 + (i + 1) * 6 };
                data.extend_from_slice(&next.to_le_bytes());
            }
            data
        }
        assert_eq!(tiff_page_info(&empty_ifds(4096), 4095), Some((4096, None)));
        assert_eq!(tiff_page_info(&empty_ifds(4097), 0), None);
        let mut cyclic = empty_ifds(2);
        cyclic[16..20].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(tiff_page_info(&cyclic, 0), None);
    }

    /// Собрать little-endian TIFF-блоб с IFD0 (Make) и Exif SubIFD
    /// (выдержка, диафрагма, ISO) — синтетический, но структурно валидный.
    fn synth_tiff() -> Vec<u8> {
        // Смещения: заголовок 8 байт, IFD0 @ 8, ExifIFD @ 8 + 2 + 12*2 + 4.
        let ifd0_off: u32 = 8;
        let exif_off: u32 = ifd0_off + 2 + 12 * 2 + 4;
        let strings_off: u32 = exif_off + 2 + 12 * 3 + 4;
        let rationals_off: u32 = strings_off + 16;

        let mut v = Vec::new();
        v.extend_from_slice(b"II"); // little-endian
        v.extend_from_slice(&42u16.to_le_bytes());
        v.extend_from_slice(&ifd0_off.to_le_bytes());

        // IFD0: Make (0x010F, ASCII), ExifIFD-ссылка (0x8769, LONG).
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&0x010Fu16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        v.extend_from_slice(&9u32.to_le_bytes()); // "TestCam\0" (9 байт > 4 — по смещению)
        v.extend_from_slice(&strings_off.to_le_bytes());
        v.extend_from_slice(&0x8769u16.to_le_bytes());
        v.extend_from_slice(&4u16.to_le_bytes()); // LONG
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&exif_off.to_le_bytes()); // инлайн
        v.extend_from_slice(&0u32.to_le_bytes()); // next IFD = нет

        // Exif SubIFD: ExposureTime (RATIONAL), ISO (SHORT), FNumber (RATIONAL).
        v.extend_from_slice(&3u16.to_le_bytes());
        v.extend_from_slice(&0x829Au16.to_le_bytes());
        v.extend_from_slice(&5u16.to_le_bytes()); // RATIONAL
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&rationals_off.to_le_bytes());
        v.extend_from_slice(&0x8827u16.to_le_bytes());
        v.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&400u16.to_le_bytes()); // инлайн: ISO 400
        v.extend_from_slice(&[0, 0]); // дополнение поля value до 4 байт
        v.extend_from_slice(&0x829Du16.to_le_bytes());
        v.extend_from_slice(&5u16.to_le_bytes()); // RATIONAL
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&(rationals_off + 8).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());

        // Строки: "TestCam\0" + дополнение до ровно 16 байт (после них —
        // рациональные ровно на rationals_off).
        v.extend_from_slice(b"TestCam\0XXXXXXXX");

        // Рациональные: 1/250 (выдержка), 28/10 (f/2.8).
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&250u32.to_le_bytes());
        v.extend_from_slice(&28u32.to_le_bytes());
        v.extend_from_slice(&10u32.to_le_bytes());

        v
    }

    #[test]
    fn tiff_tags_reads_synth_exif() {
        let tiff = synth_tiff();
        let tags = tiff_tags(&tiff);
        assert_eq!(parse(&tiff, "tif"), tags);
        assert_eq!(
            tags.iter()
                .find(|(l, _)| l == "Камера")
                .map(|(_, v)| v.as_str()),
            Some("TestCam")
        );
        assert_eq!(
            tags.iter()
                .find(|(l, _)| l == "Выдержка")
                .map(|(_, v)| v.as_str()),
            Some("1/250 с")
        );
        assert_eq!(
            tags.iter()
                .find(|(l, _)| l == "Диафрагма")
                .map(|(_, v)| v.as_str()),
            Some("f/2.8")
        );
        assert_eq!(
            tags.iter()
                .find(|(l, _)| l == "Чувствительность")
                .map(|(_, v)| v.as_str()),
            Some("ISO 400")
        );
    }

    #[test]
    fn tiff_primary_orientation_uses_file_byte_order() {
        let le = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let be = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x08\0\0\0\0\0\0";
        assert_eq!(orientation(le), Some(6));
        assert_eq!(orientation(be), Some(8));
        assert_eq!(orientation(&be[..18]), None);
        assert_eq!(orientation(b"II*\0\xff\xff\xff\xff"), None);
    }

    #[test]
    fn jpeg_xmp_before_exif_and_truncated_app1() {
        let mut jpeg = b"\xff\xd8\xff\xe1\0\x05XMP\xff\xe1".to_vec();
        let tiff = synth_tiff();
        jpeg.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        assert_eq!(parse(&jpeg, "png"), tiff_tags(&tiff));
        jpeg.pop();
        assert_eq!(jpeg_exif_blob(&jpeg), None);
    }

    #[test]
    fn malformed_counts_and_big_endian_short() {
        let mut entry = IfdEntry {
            tag: 0x8827,
            type_: 3,
            count: 1,
            raw: [1, 144, 0, 0],
        };
        assert_eq!(ifd_value_u32(&[], entry, false), Some(400));
        for count in [0, u32::MAX, 3] {
            entry.count = count;
            assert_eq!(ifd_value_u32(&[], entry, false), None);
        }
        let mut tiff = synth_tiff();
        // Exif SubIFD at 38, second entry (ISO), count field.
        tiff[56..60].copy_from_slice(&u32::MAX.to_le_bytes());
        let tags = tiff_tags(&tiff);
        assert_eq!(tags.len(), 3);
        assert!(!tags.iter().any(|(_, v)| v.starts_with("ISO ")));
    }

    #[test]
    fn icc_desc_v2_and_v4_respect_tag_extent() {
        let mut profile = vec![0; 128];
        profile.extend_from_slice(&1u32.to_be_bytes());
        profile.extend_from_slice(b"desc");
        profile.extend_from_slice(&144u32.to_be_bytes());
        for (body, expected) in [
            (b"desc\0\0\0\0\0\0\0\x05sRGB\0".as_slice(), "sRGB"),
            (
                b"mluc\0\0\0\0\0\0\0\x01\0\0\0\x0cruRU\0\0\0\x04\0\0\0\x1c\x04\x2f\0Z".as_slice(),
                "ЯZ",
            ),
        ] {
            profile.truncate(140);
            profile.extend_from_slice(&(body.len() as u32).to_be_bytes());
            profile.extend_from_slice(body);
            assert_eq!(icc_profile_name(&profile).as_deref(), Some(expected));
            profile[143] -= 2;
            assert_eq!(icc_profile_name(&profile), None);
        }
    }

    #[test]
    fn jpeg_app1_blob_is_found() {
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        let tiff = synth_tiff();
        let payload_len = 2 + 6 + tiff.len(); // длина сегмента включает себя
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&(payload_len as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]); // SOS
        let blob = jpeg_exif_blob(&jpeg).expect("TIFF-блоб найден");
        assert_eq!(blob, tiff.as_slice());
        assert_eq!(tiff_tags(blob).len(), 4);
    }

    #[test]
    fn png_exif_chunk_is_found() {
        let tiff = synth_tiff();
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&4u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&[0, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]); // CRC
        png.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
        png.extend_from_slice(b"eXIf");
        png.extend_from_slice(&tiff);
        png.extend_from_slice(&[0; 4]); // CRC
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        let blob = png_exif_blob(&png).expect("чанк eXIf найден");
        assert_eq!(blob, tiff.as_slice());
    }

    #[test]
    fn webp_exif_chunk_is_found() {
        let tiff = synth_tiff();
        // RIFF: «RIFF» + размер + «WEBP» + чанки. Перед EXIF — нечётный чанк
        // (проверка байта-паддинга выравнивания), EXIF — с JPEG-подобным
        // префиксом «Exif\0\0» (вариант некоторых энкодеров).
        let mut webp = Vec::new();
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"ODD ");
        webp.extend_from_slice(&3u32.to_le_bytes());
        webp.extend_from_slice(b"abc");
        webp.push(0); // паддинг выравнивания
        let data = [b"Exif\0\0".as_slice(), tiff.as_slice()].concat();
        webp.extend_from_slice(b"EXIF");
        webp.extend_from_slice(&(data.len() as u32).to_le_bytes());
        webp.extend_from_slice(&data);
        let riff_size = (webp.len()) as u32;
        let mut riff = Vec::new();
        riff.extend_from_slice(b"RIFF");
        riff.extend_from_slice(&riff_size.to_le_bytes());
        riff.extend_from_slice(&webp);
        let blob = webp_exif_blob(&riff).expect("чанк EXIF найден");
        assert_eq!(blob, tiff.as_slice());
        assert_eq!(tiff_tags(blob).len(), 4);
    }

    #[test]
    fn garbage_is_empty() {
        assert!(parse(b"not an image", "jpg").is_empty());
        assert!(parse(&[0xFF, 0xD8, 0x00, 0x01], "jpg").is_empty());
        assert!(parse(b"\x89PNG\r\n\x1a\ntruncated", "png").is_empty());
        assert!(parse(b"RIFF\x00\x00\x00\x00WEBP", "webp").is_empty());
        assert!(parse(b"\0\0\0\x0CJXL \r\n\x87\xA0garbage", "jxl").is_empty());
    }

    /// Синтетический GPS IFD ( little-endian): 55°45′21″ N, 37°37′2″ E,
    /// высота 150 м — раскладывается в компактные смещения от `base`.
    fn synth_gps_tiff() -> Vec<u8> {
        // Заголовок 8 байт; IFD0 @ 8 (одна запись — ссылка на GPS);
        // GPS IFD @ 8 + 2 + 12 + 4; данные (ссылки, DMS, высота) дальше.
        let ifd0_off: u32 = 8;
        let gps_off: u32 = ifd0_off + 2 + 12 + 4;
        let data_off: u32 = gps_off + 2 + 12 * 6 + 4;

        let mut v = Vec::new();
        v.extend_from_slice(b"II");
        v.extend_from_slice(&42u16.to_le_bytes());
        v.extend_from_slice(&ifd0_off.to_le_bytes());

        // IFD0: одна запись — GPS IFD-ссылка (0x8825, LONG, инлайн).
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&0x8825u16.to_le_bytes());
        v.extend_from_slice(&4u16.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&gps_off.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());

        // GPS IFD: 6 записей — ссылки сторон, широта, долгота, высота.
        v.extend_from_slice(&6u16.to_le_bytes());
        // (GPSLatitudeRef, ASCII "N\0" — инлайн)
        v.extend_from_slice(&0x0001u16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(b"N\0\0\0");
        // GPSLatitude (0x0002, RATIONAL[3], по смещению).
        v.extend_from_slice(&0x0002u16.to_le_bytes());
        v.extend_from_slice(&5u16.to_le_bytes());
        v.extend_from_slice(&3u32.to_le_bytes());
        v.extend_from_slice(&data_off.to_le_bytes());
        // (GPSLongitudeRef, ASCII "E\0" — инлайн)
        v.extend_from_slice(&0x0003u16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(b"E\0\0\0");
        // GPSLongitude (0x0004, RATIONAL[3], по смещению).
        v.extend_from_slice(&0x0004u16.to_le_bytes());
        v.extend_from_slice(&5u16.to_le_bytes());
        v.extend_from_slice(&3u32.to_le_bytes());
        v.extend_from_slice(&(data_off + 24).to_le_bytes());
        // GPSAltitudeRef (0x0005, BYTE 0 — выше уровня моря, инлайн).
        v.extend_from_slice(&0x0005u16.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&[0, 0, 0, 0]);
        // GPSAltitude (0x0006, RATIONAL, по смещению).
        v.extend_from_slice(&0x0006u16.to_le_bytes());
        v.extend_from_slice(&5u16.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&(data_off + 48).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());

        // Данные: широта 55/1, 45/1, 21/1; долгота 37/1, 37/1, 2/1; 150/1.
        let mut data = Vec::new();
        for (num, den) in [
            (55u32, 1u32),
            (45, 1),
            (21, 1),
            (37, 1),
            (37, 1),
            (2, 1),
            (150, 1),
        ] {
            data.extend_from_slice(&num.to_le_bytes());
            data.extend_from_slice(&den.to_le_bytes());
        }
        v.extend_from_slice(&data);
        v
    }

    /// GPS: DMS → десятичные градусы с точностью подписи, высота, парсинг
    /// из тега «Координаты» ( gps_coords).
    #[test]
    fn gps_dms_to_decimal() {
        let tiff = synth_gps_tiff();
        let tags = tiff_tags(&tiff);
        let coords = gps_coords(&tags).expect("координаты найдены");
        // 55°45′21″ = 55.755833…, 37°37′2″ = 37.617222…
        assert!(
            (coords.lat - 55.755833).abs() < 1.0e-5,
            "lat = {}",
            coords.lat
        );
        assert!(
            (coords.lon - 37.617222).abs() < 1.0e-5,
            "lon = {}",
            coords.lon
        );
        assert_eq!(coords.altitude, Some(150.0));
    }

    /// Южная широта / западная долгота дают отрицательные градусы.
    #[test]
    fn gps_ref_signs() {
        let mut tiff = synth_gps_tiff();
        // Меняем ссылки "N\0\0\0" → "S…", "E\0\0\0" → "W…" (инлайн-значения в IFD).
        let pos = tiff.windows(4).position(|w| w == b"N\0\0\0").unwrap();
        tiff[pos] = b'S';
        let pos = tiff.windows(4).position(|w| w == b"E\0\0\0").unwrap();
        tiff[pos] = b'W';
        let coords = gps_coords(&tiff_tags(&tiff)).expect("координаты найдены");
        assert!(coords.lat < 0.0 && coords.lon < 0.0);
        assert!((coords.lat + 55.755833).abs() < 1.0e-5);
    }

    /// Дробная выдержка < 1 с → «1/N с», длинная → секунды с дробью/целые.
    #[test]
    fn exposure_time_formats() {
        assert_eq!(fmt_exposure_time(1, 1000), "1/1000 с");
        assert_eq!(fmt_exposure_time(1, 250), "1/250 с");
        // Нечётная дробь округляется к красивому знаменателю.
        assert_eq!(fmt_exposure_time(1, 333), "1/333 с");
        assert_eq!(fmt_exposure_time(5, 2), "2.5 с");
        assert_eq!(fmt_exposure_time(2, 1), "2 с");
        assert_eq!(fmt_exposure_time(0, 1), "неизвестно");
    }

    /// Экспокоррекция (SRATIONAL) со знаком: −1.0 EV и +0.3 EV.
    #[test]
    fn exposure_bias_srational() {
        assert_eq!(fmt_exposure_bias(-3, 3), "-1.0 EV");
        assert_eq!(fmt_exposure_bias(1, 3), "+0.3 EV");
        assert_eq!(fmt_exposure_bias(0, 1), "+0.0 EV");
        assert_eq!(fmt_exposure_bias(-2, 3), "-0.7 EV");
    }

    /// Вспышка: биты «сработала/режим/красные глаза/не сработала».
    #[test]
    fn flash_description_bits() {
        assert_eq!(flash_desc(0), "не сработала");
        assert_eq!(flash_desc(1), "сработала");
        assert_eq!(flash_desc(1 | (1 << 3)), "сработала, принудительная");
        assert_eq!(flash_desc(1 | (2 << 3)), "сработала, запрет");
        assert_eq!(flash_desc(1 | (3 << 3)), "сработала, авто");
        assert_eq!(
            flash_desc(1 | (3 << 3) | (1 << 6)),
            "сработала, авто, подавление красных глаз"
        );
        assert_eq!(flash_desc(1 | 0x20), "не сработала");
    }

    /// Баланс белого / цветовое пространство: короткие коды.
    #[test]
    fn wb_and_colorspace_codes() {
        let wb = |v: u64| match v {
            1 => "ручной".to_string(),
            _ => "авто".to_string(),
        };
        let cs = |v: u64| match v {
            1 => "sRGB".to_string(),
            2 => "Adobe RGB".to_string(),
            _ => "не задано".to_string(),
        };
        assert_eq!(wb(0), "авто");
        assert_eq!(wb(1), "ручной");
        assert_eq!(cs(1), "sRGB");
        assert_eq!(cs(2), "Adobe RGB");
        assert_eq!(cs(0xFFFF), "не задано");
    }

    /// JPEG XL: бокс Exif контейнера найден и разобран.
    #[test]
    fn jxl_exif_box_is_found() {
        let tiff = synth_tiff();
        let mut jxl = Vec::new();
        jxl.extend_from_slice(&[0, 0, 0, 0xC, b'J', b'X', b'L', b' ', 0xD, 0xA, 0x87, 0xA]);
        // Пропустим боксы до Exif: фиктивный бокс размера 20.
        jxl.extend_from_slice(&20u32.to_be_bytes());
        jxl.extend_from_slice(b"junk");
        jxl.extend_from_slice(&[0; 12]);
        let payload = [0u8, 0, 0, 0]
            .iter()
            .copied()
            .chain(tiff.iter().copied())
            .collect::<Vec<u8>>();
        jxl.extend_from_slice(&(8 + payload.len() as u32).to_be_bytes());
        jxl.extend_from_slice(b"Exif");
        jxl.extend_from_slice(&payload);
        let blob = jxl_exif_blob(&jxl).expect("TIFF-блоб найден в JXL");
        assert_eq!(blob, tiff.as_slice());
        assert_eq!(tiff_tags(blob).len(), 4);
    }
}
