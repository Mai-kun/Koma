//! Лёгкий парсер EXIF-метаданных изображений (только std, без зависимостей).
//!
//! Поддержка: JPEG (APP1-сегмент «Exif\0\0») и PNG (чанк `eXIf` — там лежит
//! тот же TIFF-блоб). Извлекаются популярные теги съёмки: камера, объектив,
//! выдержка, диафрагма, ISO, фокусное расстояние, дата съёмки. Любой мусор
//! возвращает пустой список — метаданные опциональны, ошибки не фатальны.
//!
//! Вызывается ТОЛЬКО из рабочего потока декодирования (инвариант №3).

/// Распознанные EXIF-теги (подпись на русском → значение).
pub type ExifTags = Vec<(String, String)>;

/// Извлечь EXIF из файла по расширению: JPEG — APP1, PNG — чанк `eXIf`,
/// WebP — RIFF-чанк `EXIF`. Остальные форматы: фото-EXIF обычно отсутствует —
/// пустой список.
pub fn parse(bytes: &[u8], ext: &str) -> ExifTags {
    let ext = ext.to_ascii_lowercase();
    let tiff: Option<&[u8]> = match ext.as_str() {
        "jpg" | "jpeg" => jpeg_exif_blob(bytes),
        "png" => png_exif_blob(bytes),
        "webp" => webp_exif_blob(bytes),
        _ => None,
    };
    tiff.map(tiff_tags).unwrap_or_default()
}

/// Найти TIFF-блоб EXIF в JPEG: сканируем сегменты до SOS.
fn jpeg_exif_blob(bytes: &[u8]) -> Option<&[u8]> {
    // SOI + минимум данных на первый маркер.
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    loop {
        // Маркер: 0xFF, затем код (заполнители 0xFF допускаются).
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let marker = bytes[i];
        i += 1;
        match marker {
            // SOS — дальше сжатые данные, метаданных больше нет.
            0xDA | 0xD9 => return None,
            // Сегменты без длины (маркеры-стендэлоны) — пропустить.
            0x01 | 0xD0..=0xD7 => continue,
            0xE1 => {
                // APP1: длина сегмента + payload «Exif\0\0» + TIFF-блоб.
                let payload = bytes.get(i..)?;
                if payload.len() < 4 {
                    return None;
                }
                let seg_len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
                let data = payload.get(2..seg_len.min(payload.len()))?;
                return data.strip_prefix(b"Exif\0\0");
            }
            _ => {
                // Прочие сегменты: длина 2 байта (big-endian), включает себя.
                let hdr = bytes.get(i..i + 2)?;
                let seg_len = u16::from_be_bytes([hdr[0], hdr[1]]) as usize;
                i += seg_len;
            }
        }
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
    let end = (8 + riff_len).min(bytes.len());
    let mut i = 12usize;
    while i + 8 <= end {
        let kind = &bytes[i..i + 4];
        let len = u32::from_le_bytes([
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]) as usize;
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

/// Разобрать TIFF-блоб (IFD0 + SubIFD Exif) в список подписанных тегов.
fn tiff_tags(tiff: &[u8]) -> ExifTags {    let little = match tiff.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return Vec::new(),
    };
    // Магия 42 (u16 по выбранному порядку байт) + смещение IFD0.
    let Some(magic) = u16_at(tiff, 2, little) else { return Vec::new() };
    if magic != 42 {
        return Vec::new();
    }
    let Some(ifd0) = u32_at(tiff, 4, little) else { return Vec::new() };
    let ifd0 = ifd0 as usize;

    let mut out = Vec::new();
    // IFD0: камера/объектив/дата + ссылка на Exif SubIFD.
    let mut exif_sub = None;
    if let Some((entries, next)) = ifd_entries(tiff, ifd0, little) {
        for e in entries {
            match e.tag {
                0x010F => push_str(&mut out, "Камера", tiff, e, little, str::to_owned),
                0x0110 => push_str(&mut out, "Модель камеры", tiff, e, little, str::to_owned),
                0xA433 => push_str(&mut out, "Производитель объектива", tiff, e, little, str::to_owned),
                0xA434 => push_str(&mut out, "Объектив", tiff, e, little, str::to_owned),
                0x0132 => push_str(&mut out, "Дата изменения", tiff, e, little, str::to_owned),
                0x8769 => exif_sub = ifd_value_u32(tiff, e, little),
                _ => {}
            }
        }
        let _ = next; // ThumbnailIFD не нужен
    }
    // Exif SubIFD: выдержка/диафрагма/ISO/фокус/дата съёмки.
    if let Some(off) = exif_sub
        && let Some((entries, _)) = ifd_entries(tiff, off as usize, little)
    {
        for e in entries {
            match e.tag {
                0x829A => push_rational(&mut out, tiff, e, little, |sec| {
                    // Выдержка: «1/250 с» или десятичная дробь.
                    if sec.0 == 1 {
                        format!("1/{} с", sec.1)
                    } else {
                        format!("{:.1} с", sec.0 as f64 / sec.1 as f64)
                    }
                }, "Выдержка"),
                0x829D => push_rational(&mut out, tiff, e, little, |f| {
                    format!("f/{:.1}", f.0 as f64 / f.1 as f64)
                }, "Диафрагма"),
                0x8827 => push_int(&mut out, tiff, e, little, |v| format!("ISO {v}"), "Чувствительность"),
                0x920A => push_rational(&mut out, tiff, e, little, |mm| {
                    format!("{:.0} мм", mm.0 as f64 / mm.1 as f64)
                }, "Фокусное расстояние"),
                0x9003 => push_str(&mut out, "Дата съёмки", tiff, e, little, str::to_owned),
                _ => {}
            }
        }
    }
    out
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
    let Some(value) = value_string(tiff, e, little) else { return };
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
    if let Some(v) = ifd_value_u64(tiff, e, little) {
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
    let Some(off) = e.value_offset(little) else { return };
    let (Some(num), Some(den)) = (u32_at(tiff, off, little), u32_at(tiff, off + 4, little))
    else {
        return;
    };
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
    let size = e.type_size().checked_mul(e.count)? as usize;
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
fn ifd_entries(
    tiff: &[u8],
    off: usize,
    little: bool,
) -> Option<(Vec<IfdEntry>, Option<u32>)> {
    let n = u16_at(tiff, off, little)? as usize;
    let mut out = Vec::with_capacity(n);
    let mut p = off + 2;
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
    if e.count == 1 && e.type_ == 4 {
        return Some(u32_from(e.raw, little));
    }
    if e.count == 1 && e.type_ == 3 {
        return Some(u16::from_le_bytes([e.raw[0], e.raw[1]]) as u32);
    }
    let off = u32_from(e.raw, little) as usize;
    match e.type_ {
        4 => u32_at(tiff, off, little),
        3 => u16_at(tiff, off, little).map(u32::from),
        _ => None,
    }
}

/// Первое значение записи как u64 (беззнаковые типы).
fn ifd_value_u64(tiff: &[u8], e: IfdEntry, little: bool) -> Option<u64> {
    if e.count == 1 {
        return ifd_value_u32(tiff, e, little).map(u64::from);
    }
    // Массив (ISO может быть SHORT[2]): первое значение по смещению или инлайн.
    
    match e.type_ {
        3 => {
            if e.count * 2 <= 4 {
                Some(u16_from([e.raw[0], e.raw[1]], little) as u64)
            } else {
                let off = u32_from(e.raw, little) as usize;
                u16_at(tiff, off, little).map(u64::from)
            }
        }
        4 => {
            if e.count * 4 <= 4 {
                Some(u32_from(e.raw, little) as u64)
            } else {
                let off = u32_from(e.raw, little) as usize;
                u32_at(tiff, off, little).map(u64::from)
            }
        }
        _ => None,
    }
}

fn u16_at(bytes: &[u8], off: usize, little: bool) -> Option<u16> {
    let b = bytes.get(off..off + 2)?;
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
    let b = bytes.get(off..off + 4)?;
    Some(u32_from([b[0], b[1], b[2], b[3]], little))
}

fn u32_from(b: [u8; 4], little: bool) -> u32 {
    if little {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            tags.iter().find(|(l, _)| l == "Камера").map(|(_, v)| v.as_str()),
            Some("TestCam")
        );
        assert_eq!(
            tags.iter().find(|(l, _)| l == "Выдержка").map(|(_, v)| v.as_str()),
            Some("1/250 с")
        );
        assert_eq!(
            tags.iter().find(|(l, _)| l == "Диафрагма").map(|(_, v)| v.as_str()),
            Some("f/2.8")
        );
        assert_eq!(
            tags.iter().find(|(l, _)| l == "Чувствительность").map(|(_, v)| v.as_str()),
            Some("ISO 400")
        );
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
    }
}
