use std::{fs::File, io::Read, path::Path};
use uuid::Uuid;

pub const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp", "avif"];
pub const LIMIT: u64 = 15 * 1024 * 1024;
const MAX_SIDE: u32 = 16_384;
const MAX_PIXELS: u64 = 64_000_000;

fn canonical_extension(extension: &str) -> Option<&'static str> {
    let extension = EXTENSIONS
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(extension))?;
    Some(if extension == "jpeg" {
        "jpg"
    } else {
        extension
    })
}

fn managed_id(id: &str) -> bool {
    let Ok(parsed) = Uuid::parse_str(id) else {
        return false;
    };
    parsed.get_version_num() == 4
        && (parsed.simple().to_string() == id || parsed.hyphenated().to_string() == id)
}

pub fn managed_extension(name: &str) -> Option<&'static str> {
    let (stem, extension) = name.rsplit_once('.')?;
    if stem != "background" && !stem.strip_prefix("background-").is_some_and(managed_id) {
        return None;
    }
    EXTENSIONS
        .contains(&extension)
        .then(|| canonical_extension(extension))
        .flatten()
}

pub fn managed_temporary_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".tmp") else {
        return false;
    };
    managed_extension(stem).is_some()
        || stem
            .rsplit_once('.')
            .is_some_and(|(file, id)| managed_id(id) && managed_extension(file).is_some())
}

pub fn read(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("背景图片格式无效".into());
    }
    if metadata.len() > LIMIT {
        return Err("背景图片须小于或等于 15 MB".into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("背景图片须小于或等于 15 MB".into());
    }
    Ok(bytes)
}

pub fn validate(extension: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > LIMIT {
        return Err("背景图片须小于或等于 15 MB".into());
    }
    let valid = match extension {
        "png" => png(bytes),
        "jpg" => jpeg(bytes),
        "webp" => webp(bytes),
        "gif" => gif(bytes),
        "bmp" => bmp(bytes),
        "avif" => avif(bytes),
        _ => None,
    };
    valid.ok_or_else(|| "背景图片格式无效".into())
}

fn dimensions(width: u32, height: u32) -> Option<()> {
    (width > 0
        && height > 0
        && width <= MAX_SIDE
        && height <= MAX_SIDE
        && u64::from(width) * u64::from(height) <= MAX_PIXELS)
        .then_some(())
}

fn be32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn le32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn le16(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u16::from_le_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?) as u32)
}

fn be16(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u16::from_be_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?) as u32)
}

fn png(bytes: &[u8]) -> Option<()> {
    let mut chunks = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let mut header = false;
    let mut image_data = false;
    while !chunks.is_empty() {
        let length = be32(chunks, 0)? as usize;
        let end = 8usize.checked_add(length)?;
        let kind = chunks.get(4..8)?;
        let data = chunks.get(8..end)?;
        if crc32fast::hash(chunks.get(4..end)?) != be32(chunks, end)? {
            return None;
        }
        chunks = chunks.get(end + 4..)?;
        if !header {
            if kind != b"IHDR" || length != 13 || data[10..12] != [0, 0] || data[12] > 1 {
                return None;
            }
            dimensions(be32(data, 0)?, be32(data, 4)?)?;
            header = true;
            continue;
        }
        match kind {
            b"IHDR" => return None,
            b"IDAT" => image_data |= length > 0,
            b"IEND" => return (image_data && length == 0 && chunks.is_empty()).then_some(()),
            _ => {}
        }
    }
    None
}

fn jpeg(bytes: &[u8]) -> Option<()> {
    let mut rest = bytes.strip_prefix(b"\xff\xd8")?;
    let mut frame = false;
    let mut scan = false;
    while let Some(marker) = rest.strip_prefix(b"\xff") {
        rest = skip_ff(marker);
        let (&marker, tail) = rest.split_first()?;
        if marker == 0xd9 {
            return (frame && scan).then_some(());
        }
        if matches!(marker, 0x00 | 0xd0..=0xd8) {
            return None;
        }
        // TEM is legal without a length. All frame/tables/scan markers carry a segment.
        if marker == 0x01 {
            rest = tail;
            continue;
        }
        let length = be16(tail, 0)? as usize;
        let segment = tail.get(2..length)?;
        rest = tail.get(length..)?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            dimensions(be16(segment, 3)?, be16(segment, 1)?)?;
            let components = *segment.get(5)? as usize;
            if components == 0 || segment.len() != 6 + components * 3 {
                return None;
            }
            frame = true;
        } else if marker == 0xda {
            let components = *segment.first()? as usize;
            if !frame || components == 0 || segment.len() != 4 + components * 2 {
                return None;
            }
            let mut consumed = 0;
            loop {
                let offset = rest.iter().position(|byte| *byte == 0xff)?;
                consumed += offset;
                let marker_start = &rest[offset..];
                let code = skip_ff(marker_start);
                if !matches!(code.first()?, 0x00 | 0xd0..=0xd7) {
                    rest = marker_start;
                    break;
                }
                if code[0] == 0 {
                    consumed += 1;
                }
                rest = &code[1..];
            }
            if consumed == 0 {
                return None;
            }
            scan = true;
        }
    }
    None
}

fn skip_ff(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.iter().take_while(|&&byte| byte == 0xff).count()..]
}

fn riff_chunk(bytes: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let length = le32(bytes, 4)? as usize;
    let end = 8usize.checked_add(length)?;
    Some((
        bytes.get(..4)?,
        bytes.get(8..end)?,
        bytes.get(end + length % 2..)?,
    ))
}

fn webp_frame(kind: &[u8], data: &[u8]) -> Option<()> {
    match kind {
        b"VP8 " => {
            if data.len() <= 10 || data[0] & 1 != 0 || data[3..6] != [0x9d, 0x01, 0x2a] {
                return None;
            }
            dimensions(le16(data, 6)? & 0x3fff, le16(data, 8)? & 0x3fff)
        }
        b"VP8L" => {
            if data.len() <= 5 || data[0] != 0x2f {
                return None;
            }
            let fields = le32(data, 1)?;
            if fields >> 29 != 0 {
                return None;
            }
            dimensions((fields & 0x3fff) + 1, ((fields >> 14) & 0x3fff) + 1)
        }
        _ => None,
    }
}

fn le24(bytes: &[u8], offset: usize) -> Option<u32> {
    let b = bytes.get(offset..offset + 3)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], 0]))
}

fn webp(bytes: &[u8]) -> Option<()> {
    let mut chunks = bytes.get(12..)?;
    if !bytes.starts_with(b"RIFF")
        || &bytes[8..12] != b"WEBP"
        || u64::from(le32(bytes, 4)?) + 8 != bytes.len() as u64
    {
        return None;
    }
    let mut animated = false;
    let mut image = false;
    while !chunks.is_empty() {
        let (kind, data, tail) = riff_chunk(chunks)?;
        chunks = tail;
        match kind {
            b"VP8X" => {
                if data.len() != 10 {
                    return None;
                }
                dimensions(le24(data, 4)? + 1, le24(data, 7)? + 1)?;
                animated = data[0] & 2 != 0;
            }
            b"VP8 " | b"VP8L" => {
                webp_frame(kind, data)?;
                image = true;
            }
            b"ANMF" if animated => {
                dimensions(le24(data, 6)? + 1, le24(data, 9)? + 1)?;
                let mut frame = data.get(16..)?;
                let mut found = false;
                while !frame.is_empty() {
                    let (kind, data, tail) = riff_chunk(frame)?;
                    if matches!(kind, b"VP8 " | b"VP8L") {
                        webp_frame(kind, data)?;
                        found = true;
                    }
                    frame = tail;
                }
                if !found {
                    return None;
                }
                image = true;
            }
            _ => {}
        }
    }
    image.then_some(())
}

fn gif_sub_blocks(mut bytes: &[u8]) -> Option<(&[u8], bool)> {
    let mut payload = false;
    while let Some((&length, rest)) = bytes.split_first() {
        if length == 0 {
            return Some((rest, payload));
        }
        payload = true;
        bytes = rest.get(length as usize..)?;
    }
    None
}

fn gif_palette_size(flags: u8) -> usize {
    if flags & 0x80 != 0 {
        3 * (2 << (flags & 7))
    } else {
        0
    }
}

fn gif(bytes: &[u8]) -> Option<()> {
    if !bytes.starts_with(b"GIF89a") && !bytes.starts_with(b"GIF87a") {
        return None;
    }
    dimensions(le16(bytes, 6)?, le16(bytes, 8)?)?;
    let mut rest = bytes.get(13 + gif_palette_size(*bytes.get(10)?)..)?;
    let mut image = false;
    while let Some((&kind, data)) = rest.split_first() {
        match kind {
            0x21 => rest = gif_sub_blocks(data.get(1..)?)?.0,
            0x2c => {
                dimensions(le16(data, 4)?, le16(data, 6)?)?;
                let raster = data.get(9 + gif_palette_size(*data.get(8)?)..)?;
                if !matches!(raster.first()?, 2..=8) {
                    return None;
                }
                let (tail, payload) = gif_sub_blocks(&raster[1..])?;
                if !payload {
                    return None;
                }
                image = true;
                rest = tail;
            }
            0x3b => return (image && data.is_empty()).then_some(()),
            _ => return None,
        }
    }
    None
}

fn bmp(bytes: &[u8]) -> Option<()> {
    if !bytes.starts_with(b"BM") || le32(bytes, 2)? as usize != bytes.len() {
        return None;
    }
    let offset = le32(bytes, 10)? as usize;
    let dib = le32(bytes, 14)? as usize;
    if offset < 14usize.checked_add(dib)? {
        return None;
    }
    let pixels = bytes.get(offset..)?;
    let (width, height, planes, bits, compression, data_size) = match dib {
        12 => (
            le16(bytes, 18)?,
            le16(bytes, 20)?,
            le16(bytes, 22)?,
            le16(bytes, 24)?,
            0,
            0,
        ),
        40.. => (
            le32(bytes, 18)?,
            (le32(bytes, 22)? as i32).unsigned_abs(),
            le16(bytes, 26)?,
            le16(bytes, 28)?,
            le32(bytes, 30)?,
            le32(bytes, 34)?,
        ),
        _ => return None,
    };
    dimensions(width, height)?;
    if planes != 1 || !matches!(bits, 1 | 2 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    let required = match compression {
        0 | 3 | 6 => (width * bits).div_ceil(32) * 4 * height,
        1 | 2 if data_size > 0 => data_size,
        _ => return None,
    };
    (pixels.len() >= required as usize).then_some(())
}

fn iso_box(bytes: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let kind = bytes.get(4..8)?;
    let (size, header) = match be32(bytes, 0)? {
        0 => (bytes.len() as u64, 8),
        1 => (u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?), 16),
        size => (u64::from(size), 8),
    };
    let size = usize::try_from(size).ok()?;
    Some((kind, bytes.get(header..size)?, bytes.get(size..)?))
}

fn avif_properties(
    mut boxes: &[u8],
    container: &[u8],
    dimensions_found: &mut bool,
    data_found: &mut bool,
) -> Option<()> {
    while !boxes.is_empty() {
        let (kind, data, rest) = iso_box(boxes)?;
        boxes = rest;
        match (container, kind) {
            (b"meta", b"iprp") | (b"iprp", b"ipco") => {
                avif_properties(data, kind, dimensions_found, data_found)?
            }
            (b"ipco", b"ispe") => {
                if data.len() != 12 {
                    return None;
                }
                dimensions(be32(data, 4)?, be32(data, 8)?)?;
                *dimensions_found = true;
            }
            (b"meta", b"idat") => *data_found |= !data.is_empty(),
            _ => {}
        }
    }
    Some(())
}

fn avif_track(mut boxes: &[u8], container: &[u8], dimensions_found: &mut bool) -> Option<()> {
    while !boxes.is_empty() {
        let (kind, data, rest) = iso_box(boxes)?;
        boxes = rest;
        let children = match (container, kind) {
            (b"moov", b"trak") | (b"trak", b"mdia") | (b"mdia", b"minf") | (b"minf", b"stbl") => {
                data
            }
            (b"stbl", b"stsd") => data.get(8..)?,
            (b"stsd", b"av01") => {
                dimensions(be16(data, 24)?, be16(data, 26)?)?;
                *dimensions_found = true;
                continue;
            }
            _ => continue,
        };
        avif_track(children, kind, dimensions_found)?;
    }
    Some(())
}

fn avif(bytes: &[u8]) -> Option<()> {
    let (kind, brands, mut boxes) = iso_box(bytes)?;
    if kind != b"ftyp" || brands.len() < 8 || brands.len() % 4 != 0 {
        return None;
    }
    let supported = |brand: &[u8]| matches!(brand, b"avif" | b"avis");
    if !supported(&brands[..4]) && !brands[8..].chunks_exact(4).any(supported) {
        return None;
    }
    let mut dimensions_found = false;
    let mut data_found = false;
    while !boxes.is_empty() {
        let (kind, data, rest) = iso_box(boxes)?;
        boxes = rest;
        match kind {
            b"meta" => {
                avif_properties(data.get(4..)?, kind, &mut dimensions_found, &mut data_found)?
            }
            b"moov" => avif_track(data, kind, &mut dimensions_found)?,
            b"mdat" => data_found |= !data.is_empty(),
            _ => {}
        }
    }
    (dimensions_found && data_found).then_some(())
}

pub fn selected_image(path: &Path) -> Result<(&'static str, Vec<u8>), String> {
    let bytes = read(path)?;
    let format = path
        .extension()
        .and_then(|value| value.to_str())
        .and_then(canonical_extension)
        .ok_or("背景图片格式无效")?;
    validate(format, &bytes)?;
    Ok((format, bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    pub(crate) fn png_fixture() -> Vec<u8> {
        STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGOoXffpPwAG5gMdbeS1iAAAAABJRU5ErkJggg==").unwrap()
    }

    fn jpeg_fixture() -> Vec<u8> {
        STANDARD.decode(concat!(
            "/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMU",
            "FRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQU",
            "FBQUFBQUFBT/wAARCAABAAEDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUF",
            "BAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVW",
            "V1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi",
            "4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAEC",
            "AxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVm",
            "Z2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq",
            "8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD8qqKKKAP/2Q==",
        )).unwrap()
    }

    pub(crate) fn gif_fixture() -> Vec<u8> {
        STANDARD
            .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
            .unwrap()
    }

    fn avif_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        [
            ((payload.len() + 8) as u32).to_be_bytes().as_slice(),
            kind,
            payload,
        ]
        .concat()
    }

    #[test]
    fn recognizes_supported_structures_and_rejects_truncation() {
        let mut bmp = vec![0; 58];
        bmp[..2].copy_from_slice(b"BM");
        for (offset, value) in [(2, 58u32), (10, 54), (14, 40), (18, 1), (22, 1)] {
            bmp[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        bmp[26] = 1;
        bmp[28] = 24;
        let webp = b"RIFF\x12\0\0\0WEBPVP8L\x06\0\0\0\x2f\0\0\0\0\x01";
        let ispe = avif_box(b"ispe", b"\0\0\0\0\0\0\0\x01\0\0\0\x01");
        let properties = avif_box(b"iprp", &avif_box(b"ipco", &ispe));
        let avif = [
            avif_box(b"ftyp", b"avif\0\0\0\0"),
            avif_box(b"meta", &[&[0; 4], properties.as_slice()].concat()),
            avif_box(b"mdat", b"payload"),
        ]
        .concat();
        for (format, bytes) in [
            ("png", png_fixture()),
            ("jpg", jpeg_fixture()),
            ("gif", gif_fixture()),
            ("bmp", bmp),
            ("webp", webp.to_vec()),
            ("avif", avif),
        ] {
            assert!(validate(format, &bytes).is_ok(), "{format}");
            assert!(
                validate(format, &bytes[..bytes.len() - 1]).is_err(),
                "truncated {format}"
            );
        }
    }

    #[test]
    fn validates_dimensions_and_png_chunk_checksum() {
        let mut png = png_fixture();
        png[16..20].copy_from_slice(&16_385u32.to_be_bytes());
        let crc = crc32fast::hash(&png[12..29]).to_be_bytes();
        png[29..33].copy_from_slice(&crc);
        assert!(validate("png", &png).is_err());
        assert!(dimensions(16_384, 4_000).is_none());
        assert!(dimensions(8_000, 8_000).is_some());
        let mut png = png_fixture();
        png[42] ^= 1;
        assert!(validate("png", &png).is_err());
    }

    #[test]
    fn selected_image_checks_file_size_and_extension_against_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let jpg = dir.path().join("image.JPEG");
        let fake_png = dir.path().join("renamed.png");
        let bytes = jpeg_fixture();
        std::fs::write(&jpg, &bytes).unwrap();
        std::fs::write(&fake_png, &bytes).unwrap();
        assert_eq!(selected_image(&jpg).unwrap(), ("jpg", bytes));
        assert!(selected_image(&fake_png).is_err());
        File::create(&fake_png).unwrap().set_len(LIMIT + 1).unwrap();
        assert!(selected_image(&fake_png).unwrap_err().contains("15 MB"));
    }
}
