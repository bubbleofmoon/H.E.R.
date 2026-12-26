//! Verify an original attachment in memory, independent of its name or gateway type.
use crate::media_normalize::{webp_decode_safe, DECODE_GATE};
use image::{ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;

pub(super) struct Still {
    pub(super) mime: &'static str,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) fn inspect(bytes: &[u8], max_pixels: u64) -> Option<Still> {
    let format = image::guess_format(bytes).ok();
    let (mime, (width, height)) = match format {
        Some(ImageFormat::Png) => ("image/png", png(bytes)?),
        Some(ImageFormat::Jpeg) => ("image/jpeg", jpeg(bytes)?),
        Some(ImageFormat::WebP) => ("image/webp", webp(bytes)?),
        Some(ImageFormat::Bmp) => ("image/bmp", bmp(bytes)?),
        Some(ImageFormat::Tiff) => ("image/tiff", tiff(bytes)?),
        _ if bytes.get(4..8) == Some(b"ftyp") => ("image/heic", heic(bytes)?),
        _ => return None,
    };
    let pixels = u64::from(width) * u64::from(height);
    let (short, long) = (width.min(height), width.max(height));
    if short <= 10
        || long > 7680
        || short > 4320
        || long > 200 * short
        || pixels > max_pixels
        || ((long >= 3840 || short >= 2160)
            && !matches!(format, Some(ImageFormat::Png | ImageFormat::Jpeg)))
    {
        return None;
    }

    // Reuse the shared codec gate and working-set preflight. For opaque formats
    // and large originals the bounded container inspection is the whole check.
    let decode = match format {
        Some(ImageFormat::WebP) => webp_decode_safe(bytes, width.into(), height.into())?,
        Some(ImageFormat::Png) => true,
        Some(ImageFormat::Jpeg) => pixels * 12 + 2 * bytes.len() as u64 <= 192 * 1024 * 1024,
        _ => false,
    };
    if decode {
        // Avoid queuing a decoder after the owning turn's deadline.
        let _guard = DECODE_GATE.try_lock().ok()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(width);
        limits.max_image_height = Some(height);
        std::panic::catch_unwind(move || {
            // PNG writes into the final buffer. Budget 64 MiB for the reader
            // plus 128 MiB for pixels, including an entire 8-bit RGBA 8K frame.
            limits.max_alloc = Some(if format == Some(ImageFormat::Png) {
                64 * 1024 * 1024
            } else {
                128 * 1024 * 1024
            });
            let mut reader = ImageReader::with_format(Cursor::new(bytes), format?);
            reader.limits(limits);
            let decoder = reader.into_decoder().ok()?;
            if decoder.dimensions() != (width, height) {
                return None;
            }
            let n = usize::try_from(decoder.total_bytes()).ok()?;
            if n <= 128 * 1024 * 1024 {
                decoder.read_image(&mut vec![0; n]).ok()?;
            }
            Some(())
        })
        .ok()??;
    }
    Some(Still {
        mime,
        width,
        height,
    })
}

pub(super) fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (item, rest) = bytes.split_at_checked(len)?;
    *bytes = rest;
    Some(item)
}

pub(super) fn be32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.first_chunk().copied()?))
}

pub(super) fn le32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.first_chunk().copied()?))
}

fn be16(bytes: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.first_chunk().copied()?))
}

// Check even ancillary chunks and IEND. A pixel decoder may stop at IDAT.
pub(super) fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    !bytes
        .iter()
        .fold(u32::MAX, |v, b| (v >> 8) ^ TABLE[usize::from(v as u8 ^ b)])
}

pub(super) fn png_chunk<'a>(chunks: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let len = be32(take(chunks, 4)?)? as usize;
    let chunk = take(chunks, len.checked_add(4)?)?;
    (crc32(chunk) == be32(take(chunks, 4)?)?).then(|| chunk.split_at(4))
}

fn png(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut chunks = bytes.get(8..)?;
    let mut size = None;
    let mut compressed = 0u64;
    while !chunks.is_empty() {
        let (kind, data) = png_chunk(&mut chunks)?;
        match kind {
            b"IHDR" if size.is_none() && data.len() == 13 => {
                size = Some((be32(data)?, be32(&data[4..])?))
            }
            _ if size.is_none() => return None,
            b"IHDR" | b"acTL" | b"fcTL" | b"fdAT" => return None,
            b"IDAT" => compressed += data.len() as u64,
            // The longest DEFLATE match is 258 bytes and needs at least two bits.
            b"IEND" if compressed > 6 && data.is_empty() && chunks.is_empty() => {
                let (w, h) = size?;
                return (u64::from(w).div_ceil(8) * u64::from(h) <= (compressed - 6) * 1032)
                    .then_some((w, h));
            }
            b"IEND" => return None,
            _ => (),
        }
    }
    None
}

// Entropy-coded scan data escapes literal FF and may include restart markers.
// Walk to the actual EOI so concatenated stills cannot pass as one photo.
pub(super) fn jpeg(mut bytes: &[u8]) -> Option<(u32, u32)> {
    take(&mut bytes, 2)?;
    let mut size = None;
    let mut scan = false;
    let mut quant = false;
    let mut huffman = false;
    let mut entropy = 0u64;
    loop {
        if scan {
            let n = bytes.iter().position(|&n| n == 0xff)?;
            entropy += n as u64;
            bytes = &bytes[n..];
        }
        bytes = bytes.strip_prefix(&[0xff])?;
        while let Some(rest) = bytes.strip_prefix(&[0xff]) {
            bytes = rest;
        }
        let marker = take(&mut bytes, 1)?[0];
        match marker {
            0 if scan => {
                entropy += 1;
                continue;
            }
            0xd0..=0xd7 if scan => continue,
            0xd9 if scan && bytes.is_empty() => {
                let (w, h) = size?;
                // At least one DC bit per MCU, even for progressive coding
                // with maximum 4x4 sampling (32 x 32 pixels per MCU).
                let units = u64::from(w).div_ceil(32) * u64::from(h).div_ceil(32);
                return (units <= entropy * 8).then_some((w, h));
            }
            0 | 0xd0..=0xd9 => return None,
            _ => (),
        }
        let segment = take(&mut bytes, 2)?;
        let data = take(&mut bytes, usize::from(be16(segment)?).checked_sub(2)?)?;
        match marker {
            0xc0..=0xc2
                if size.is_none()
                    && data.len() >= 9
                    && data.len() == 6 + 3 * usize::from(data[5]) =>
            {
                size = Some((be16(&data[3..])?.into(), be16(&data[1..])?.into()));
            }
            0xda if quant
                && huffman
                && size.is_some()
                && data.len() >= 6
                && data.len() == 4 + 2 * usize::from(data[0])
                && !bytes.starts_with(&[0xff, 0xd9]) => {}
            0xc4 if data.len() >= 18 => huffman = true,
            0xdb if data.len() >= 65 => quant = true,
            0xdd | 0xe0..=0xef | 0xfe => (),
            _ => return None,
        }
        scan = marker == 0xda;
    }
}

pub(super) fn webp(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(8..12) != Some(b"WEBP") || le32(&bytes[4..])? as usize != bytes.len() - 8 {
        return None;
    }
    let mut chunks = &bytes[12..];
    let mut size = None;
    let mut canvas = None;
    let mut alpha = false;
    while !chunks.is_empty() {
        let header = take(&mut chunks, 8)?;
        let len = le32(&header[4..])? as usize;
        let data = take(&mut chunks, len)?;
        take(&mut chunks, len % 2)?;
        match &header[..4] {
            b"VP8X" if canvas.is_none() && size.is_none() && len == 10 && data[0] & 0xc3 == 0 => {
                let side = |i| 1 + u32::from_le_bytes([data[i], data[i + 1], data[i + 2], 0]);
                canvas = Some((side(4), side(7)));
            }
            b"VP8L"
                if !alpha
                    && size.is_none()
                    && len >= 8
                    && data[0] == 0x2f
                    && data[4] & 0xe0 == 0 =>
            {
                let bits = le32(&data[1..])?;
                size = Some((1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff)));
            }
            b"VP8 "
                if size.is_none()
                    && len > 10
                    && data[0] & 1 == 0
                    && data[3..6] == [0x9d, 1, 0x2a] =>
            {
                let bits = le32(&data[6..])?;
                size = Some((bits & 0x3fff, (bits >> 16) & 0x3fff));
            }
            b"ALPH" if !alpha && size.is_none() && len > 1 => {
                let (w, h) = canvas?;
                if data[0] & 0xc0 != 0
                    || !match data[0] & 3 {
                        0 => len as u64 == 1 + u64::from(w) * u64::from(h),
                        1 => len >= 4,
                        _ => false,
                    }
                {
                    return None;
                }
                alpha = true;
            }
            b"ICCP" | b"EXIF" | b"XMP " if canvas.is_some() => (),
            _ => return None,
        }
    }
    if canvas.is_some() && size != canvas {
        return None;
    }
    size
}

fn bmp(bytes: &[u8]) -> Option<(u32, u32)> {
    let header = bytes.get(..54)?;
    let offset = le32(&header[10..])?;
    let dib = le32(&header[14..])?;
    let width = le32(&header[18..])?;
    let height = (le32(&header[22..])? as i32).unsigned_abs();
    let depth = u32::from(u16::from_le_bytes([header[28], header[29]]));
    let compression = le32(&header[30..])?;
    let colors = le32(&header[46..])?;
    let palette = if depth <= 8 && colors == 0 {
        1 << depth
    } else {
        colors
    };
    if le32(&header[2..])? as usize != bytes.len()
        || !matches!(dib, 40 | 52 | 56 | 108 | 124)
        || header[26..28] != [1, 0]
        || !matches!(depth, 1 | 4 | 8 | 16 | 24 | 32)
        || !(compression == 0 || compression == 3 && matches!(depth, 16 | 32))
        || offset
            < (14 + dib.max(if compression == 3 { 52 } else { 40 }))
                .checked_add(palette.checked_mul(4)?)?
    {
        return None;
    }
    let stride = width.checked_mul(depth)?.div_ceil(32) * 4;
    let size = stride.checked_mul(height)?;
    let declared = le32(&header[34..])?;
    (offset.checked_add(size)? as usize <= bytes.len() && (declared == 0 || declared == size))
        .then_some((width, height))
}

// Classic TIFF, one directory and independently bounded strips. No SubIFDs.
fn tiff(bytes: &[u8]) -> Option<(u32, u32)> {
    let little = bytes.starts_with(b"II");
    let word = |b: &[u8]| -> Option<u16> {
        let a = *b.first_chunk()?;
        Some(if little {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        })
    };
    let long = if little { le32 } else { be32 };
    let start = long(bytes.get(4..)?)? as usize;
    if start < 8 {
        return None;
    }
    let mut ifd = bytes.get(start..)?;
    let count = word(take(&mut ifd, 2)?)? as usize;
    let entries = take(&mut ifd, count * 12)?;
    if long(ifd)? != 0 {
        return None;
    }
    let mut previous = 0;
    for tag in entries.as_chunks::<12>().0 {
        let key = word(tag)?;
        if key <= previous || matches!(key, 322..=325 | 330) {
            return None;
        }
        previous = key;
        let unit = match word(&tag[2..])? {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => return None,
        };
        let len = long(&tag[4..])?.checked_mul(unit)?;
        if len > 4 && long(&tag[8..])?.checked_add(len)? as usize > bytes.len() {
            return None;
        }
    }
    let values = |key| -> Option<Vec<u32>> {
        let Some(tag) = entries
            .as_chunks::<12>()
            .0
            .iter()
            .find(|tag| word(&tag[..]) == Some(key))
        else {
            return Some(Vec::new());
        };
        let unit = match word(&tag[2..])? {
            3 => 2,
            4 => 4,
            _ => return None,
        };
        let count = long(&tag[4..])? as usize;
        if !(1..=3840).contains(&count) {
            return None;
        }
        let len = count * unit;
        let b = if len <= 4 {
            &tag[8..]
        } else {
            bytes.get(long(&tag[8..])? as usize..)?
        };
        b.get(..len)?
            .chunks_exact(unit)
            .map(|v| {
                if unit == 2 {
                    word(v).map(u32::from)
                } else {
                    long(v)
                }
            })
            .collect()
    };
    let scalar = |key, default| match values(key)?.as_slice() {
        [] => Some(default),
        [v] => Some(*v),
        _ => None,
    };
    let (w, h) = (scalar(256, 0)?, scalar(257, 0)?);
    let rows = scalar(278, h)?;
    let samples = scalar(277, 1)?;
    let compression = scalar(259, 1)?;
    let bits = values(258)?;
    let offsets = values(273)?;
    let sizes = values(279)?;
    if rows == 0
        || !matches!(scalar(262, u32::MAX)?, 0..=3 | 5 | 6 | 8)
        || offsets.len() != h.div_ceil(rows) as usize
        || sizes.len() != offsets.len()
        || scalar(284, 1)? != 1
        || !matches!(compression, 1 | 5 | 7 | 8 | 32946 | 32773)
        || !(1..=4).contains(&samples)
        || !(bits.len() == samples as usize || bits.is_empty() && samples == 1)
        || bits.iter().any(|&v| !(1..=32).contains(&v))
    {
        return None;
    }
    let row_bytes = w.checked_mul(bits.iter().sum::<u32>().max(1))?.div_ceil(8);
    let mut remaining = h;
    for (offset, size) in offsets.into_iter().zip(sizes) {
        let strip = remaining.min(rows);
        if offset < 8
            || size == 0
            || offset.checked_add(size)? as usize > bytes.len()
            || (offset as usize <= start + count * 12 + 5 && (offset + size) as usize > start)
            || compression == 1 && size != row_bytes.checked_mul(strip)?
        {
            return None;
        }
        remaining -= strip;
    }
    Some((w, h))
}

// ISO image items. Bound each table and follow direct associations only.
// Unresolved, remote, cyclic and timed presentations never become stills.
type Boxes<'a> = Vec<(&'a [u8], &'a [u8])>;

fn boxes(mut bytes: &[u8]) -> Option<Boxes<'_>> {
    let mut result = vec![];
    while !bytes.is_empty() {
        if result.len() >= 1024 {
            return None;
        }
        let header = take(&mut bytes, 8)?;
        let len = (be32(header)? as usize).checked_sub(8)?;
        result.push((&header[4..], take(&mut bytes, len)?));
    }
    Some(result)
}

fn one<'a>(list: &Boxes<'a>, key: &[u8]) -> Option<&'a [u8]> {
    let mut found = list.iter().filter(|(k, _)| *k == key);
    let item = found.next()?.1;
    found.next().is_none().then_some(item)
}

fn full<'a>(list: &Boxes<'a>, key: &[u8]) -> Option<&'a [u8]> {
    one(list, key)?.strip_prefix(&[0; 4])
}

fn next_id(bytes: &mut &[u8]) -> Option<u16> {
    be16(take(bytes, 2)?)
}

fn heic(bytes: &[u8]) -> Option<(u32, u32)> {
    let top = boxes(bytes)?;
    let ftyp = one(&top, b"ftyp")?;
    if !matches!(ftyp.get(..4)?, b"heic" | b"heix" | b"mif1")
        || !ftyp.len().is_multiple_of(4)
        || !ftyp
            .get(8..)?
            .as_chunks::<4>()
            .0
            .iter()
            .any(|b| matches!(b, b"heic" | b"heix"))
        || ftyp[8..]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|b| matches!(b, b"msf1" | b"hevc" | b"hevx" | b"hevs" | b"hevm"))
        || top
            .iter()
            .any(|(k, _)| !matches!(*k, b"ftyp" | b"meta" | b"mdat" | b"free" | b"skip"))
    {
        return None;
    }
    let mdat = one(&top, b"mdat")?;
    let start = mdat.as_ptr() as usize - bytes.as_ptr() as usize;
    let meta = boxes(full(&top, b"meta")?)?;
    if full(&meta, b"hdlr")?.get(4..8)? != b"pict"
        || meta.iter().any(|(k, _)| matches!(*k, b"dinf" | b"ipro"))
    {
        return None;
    }
    let primary = be16(full(&meta, b"pitm")?)?;
    let mut info = full(&meta, b"iinf")?;
    let count = next_id(&mut info)? as usize;
    let entries = boxes(info)?;
    if entries.len() != count {
        return None;
    }
    let props = boxes(one(&meta, b"iprp")?)?;
    let properties = boxes(one(&props, b"ipco")?)?;
    let mut associations = full(&props, b"ipma")?;
    let image_count = be32(take(&mut associations, 4)?)? as usize;
    let mut loc = one(&meta, b"iloc")?;
    let version = be32(take(&mut loc, 4)?)?;
    let sizes = take(&mut loc, 2)?;
    if !matches!(version, 0 | 0x0100_0000)
        || sizes[1] & 15 != 0
        || next_id(&mut loc)? as usize != count
    {
        return None;
    }
    let number = |buf: &mut &[u8], len| match len {
        0 => Some(0),
        4 => be32(take(buf, 4)?),
        _ => None,
    };
    let mut images = std::collections::BTreeMap::new();
    let mut grid = None;
    let mut exif = None;
    let mut remaining = bytes.len();
    for (kind, entry) in entries {
        let id = be16(entry.get(4..)?)?;
        if kind != b"infe"
            || entry[0] != 2
            || id == 0
            || be16(entry.get(6..)?)? != 0
            || next_id(&mut loc)? != id
        {
            return None;
        }
        let method = if version == 0 { 0 } else { next_id(&mut loc)? };
        if next_id(&mut loc)? != 0 {
            return None;
        } // data_reference_index
        let base = number(&mut loc, sizes[1] >> 4)?;
        if next_id(&mut loc)? != 1 {
            return None;
        }
        let offset = base.checked_add(number(&mut loc, sizes[0] >> 4)?)? as usize;
        let len = number(&mut loc, sizes[0] & 15)? as usize;
        let data = match method {
            0 => mdat.get(offset.checked_sub(start)?..)?,
            1 => one(&meta, b"idat")?.get(offset..)?,
            _ => return None,
        }
        .get(..len)?;
        // A repeated extent must not multiply the file's work allowance.
        remaining = remaining.checked_sub(len)?;
        let item_type = entry.get(8..12)?;
        if item_type == b"Exif" {
            let header = data.get(4..)?.get(be32(data)? as usize..)?;
            if exif.replace(id).is_some()
                || id == primary
                || !matches!(header.get(..4)?, b"II*\0" | b"MM\0*")
            {
                return None;
            }
            continue;
        }
        if next_id(&mut associations)? != id {
            return None;
        }
        let n = take(&mut associations, 1)?[0] as usize;
        let used = take(&mut associations, n)?
            .iter()
            .map(|i| {
                properties
                    .get(usize::from(i & 127).checked_sub(1)?)
                    .copied()
            })
            .collect::<Option<Boxes>>()?;
        let size = heic_size(&used)?;
        match item_type {
            b"hvc1" => check_hevc(one(&used, b"hvcC")?, data)?,
            b"grid"
                if id == primary && !used.iter().any(|(k, _)| *k == b"clap") && grid.is_none() =>
            {
                grid = Some(data)
            }
            _ => return None,
        }
        if images.insert(id, size).is_some() {
            return None;
        }
    }
    if !associations.is_empty()
        || !loc.is_empty()
        || images.len() != image_count
        || exif.is_some_and(|id| images.contains_key(&id))
    {
        return None;
    }
    let refs = if meta.iter().any(|(k, _)| *k == b"iref") {
        boxes(full(&meta, b"iref")?)?
    } else {
        vec![]
    };
    if refs.len() != usize::from(exif.is_some()) + usize::from(grid.is_some()) {
        return None;
    }
    if let Some(id) = exif {
        let mut target = one(&refs, b"cdsc")?;
        if next_id(&mut target)? != id
            || next_id(&mut target)? != 1
            || next_id(&mut target)? != primary
            || !target.is_empty()
        {
            return None;
        }
    }
    let (w, h) = images.remove(&primary)?;
    if let Some(data) = grid {
        check_grid(data, one(&refs, b"dimg")?, primary, (w, h), &mut images)?;
    }
    images.is_empty().then_some((w, h))
}

// ispe is the encoded canvas. A clean aperture may narrow it to the displayed crop.
fn heic_size(used: &Boxes<'_>) -> Option<(u32, u32)> {
    let dims = full(used, b"ispe")?;
    let (w, h) = (be32(dims)?, be32(dims.get(4..)?)?);
    if w == 0 || h == 0 || w > 16_384 || h > 16_384 || w * h > 64_000_000 {
        return None;
    }
    let size = if used.iter().any(|(k, _)| *k == b"clap") {
        let crop = one(used, b"clap")?;
        let side = |i: usize, max: u32| {
            let num = be32(crop.get(i..)?)?;
            let den = be32(crop.get(i + 4..)?)?;
            let offset = be32(crop.get(i + 16..)?)? as i32;
            let scale = be32(crop.get(i + 20..)?)?;
            let length = num.checked_div(den)?;
            (num.is_multiple_of(den)
                && scale != 0
                && 2 * u64::from(offset.unsigned_abs())
                    <= u64::from(max.checked_sub(length)?) * u64::from(scale))
            .then_some(length)
        };
        (side(0, w)?, side(8, h)?)
    } else {
        (w, h)
    };

    Some(size)
}

fn check_grid(
    data: &[u8],
    mut targets: &[u8],
    primary: u16,
    (w, h): (u32, u32),
    images: &mut std::collections::BTreeMap<u16, (u32, u32)>,
) -> Option<()> {
    let mut body = data.strip_prefix(&[0])?;
    let flags = take(&mut body, 3)?;
    let (rows, cols) = (u32::from(flags[1]) + 1, u32::from(flags[2]) + 1);
    let side = |buf: &mut &[u8]| match flags[0] {
        0 => Some(u32::from(next_id(buf)?)),
        1 => be32(take(buf, 4)?),
        _ => None,
    };
    if side(&mut body)? != w || side(&mut body)? != h || !body.is_empty() {
        return None;
    }
    if next_id(&mut targets)? != primary || u32::from(next_id(&mut targets)?) != rows * cols {
        return None;
    }
    let &(tw, th) = images.values().next()?;
    if w > tw * cols || h > th * rows || w <= tw * (cols - 1) || h <= th * (rows - 1) {
        return None;
    }
    for _ in 0..rows * cols {
        if images.remove(&next_id(&mut targets)?)? != (tw, th) {
            return None;
        }
    }
    if !targets.is_empty() {
        return None;
    }

    Some(())
}

fn check_hevc(mut config: &[u8], mut data: &[u8]) -> Option<()> {
    if config.len() > 64 * 1024 {
        return None;
    }
    let header = take(&mut config, 23)?;
    if header[0] != 1 || header[21] & 3 != 3 {
        return None;
    }
    let mut parameter_sets = 0;
    for _ in 0..header[22] {
        let kind = take(&mut config, 1)?[0] & 63;
        for _ in 0..next_id(&mut config)? {
            let len = usize::from(next_id(&mut config)?);
            let nal = take(&mut config, len)?;
            if !matches!(kind, 32..=34 | 39 | 40) || nal.len() < 3 || nal[0] >> 1 != kind {
                return None;
            }
            if (32..=34).contains(&kind) {
                parameter_sets |= 1 << (kind - 32);
            }
        }
    }
    if !config.is_empty() || parameter_sets != 7 {
        return None;
    }
    let mut picture = false;
    while !data.is_empty() {
        let len = be32(take(&mut data, 4)?)? as usize;
        let nal = take(&mut data, len)?;
        if nal.len() < 3 || nal[1] & 7 == 0 {
            return None;
        }
        match nal[0] >> 1 {
            16..=21 if picture != (nal[2] & 0x80 != 0) => picture = true,
            39 | 40 => (),
            _ => return None,
        }
    }
    picture.then_some(())
}

#[cfg(test)]
mod tests {
    use super::inspect;
    use image::{DynamicImage, ImageFormat};
    use std::io::Cursor;

    fn encoded(format: ImageFormat, w: u32, h: u32) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(w, h)
            .write_to(&mut data, format)
            .unwrap();
        data.into_inner()
    }

    #[test]
    fn original_stills_require_a_complete_single_image_and_fit_the_pixel_budget() {
        for (format, expected) in [
            (ImageFormat::Png, "image/png"),
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::WebP, "image/webp"),
        ] {
            let bytes = encoded(format, 19, 37);
            let still = inspect(&bytes, 703).expect("supported original");
            assert_eq!((still.mime, still.width, still.height), (expected, 19, 37));
            assert!(inspect(&bytes, 702).is_none());
            assert!(inspect(&bytes[..bytes.len() - 1], 703).is_none());
            assert!(inspect(&bytes.repeat(2), 703).is_none());
        }
    }

    fn bmp(w: u32, h: u32) -> Vec<u8> {
        let len = 54 + (3 * w).div_ceil(4) * 4 * h;
        let mut data = vec![0; len as usize];
        data[..2].copy_from_slice(b"BM");
        data[2..6].copy_from_slice(&len.to_le_bytes());
        data[10] = 54;
        data[14] = 40;
        data[18..22].copy_from_slice(&w.to_le_bytes());
        data[22..26].copy_from_slice(&(-(h as i32)).to_le_bytes());
        data[26] = 1;
        data[28] = 24;
        data
    }

    fn tiff() -> Vec<u8> {
        // Little-endian grayscale, one raw strip after the directory.
        let mut bytes = b"II*\0\x08\0\0\0\x08\0".to_vec();
        for (tag, value) in [
            (256u16, 35u16),
            (257, 23),
            (258, 8),
            (259, 1),
            (262, 1),
            (273, 110),
            (278, 23),
            (279, 805),
        ] {
            bytes.extend(tag.to_le_bytes());
            bytes.extend([3, 0, 1, 0, 0, 0]);
            bytes.extend(value.to_le_bytes());
            bytes.extend([0, 0]);
        }
        bytes.resize(110 + 805, 0);
        bytes
    }

    // Synthetic quadrants, independently decoded as 35 x 23 by libheif.
    const CROPPED: &str = concat!(
        "AAAAGGZ0eXBoZWljAAAAAG1pZjFoZWljAAABfG1ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAHBpY3QAAAAAAAAAAAAA",
        "AAAAAAAAImlsb2MAAAAAREAAAQABAAAAAAGcAAEAAAAAAAAAlwAAACNpaW5mAAAAAAABAAAAFWluZmUCAAAAAAEA",
        "AGh2YzEAAAAADnBpdG0AAAAAAAEAAAD8aXBycAAAANxpcGNvAAAAdWh2Y0MBA3AAAACQAAAAAAAe8AD8/fj4AAAP",
        "A2AAAQAYQAEMAf//A3AAAAMAkAAAAwAAAwAeugJAYQABAClCAQEDcAAAAwCQAAADAAADAB6gIIEFluqumubgIaDA",
        "gAAADIAAAAMAhGIAAQAGRAHBc8GJAAAAE2NvbHJuY2x4AAEADQAGgAAAABRpc3BlAAAAAAAAAEAAAABAAAAAKGNs",
        "YXAAAAAjAAAAAQAAABcAAAAB////4wAAAAL////XAAAAAgAAABBwaXhpAAAAAAMICAgAAAAYaXBtYQAAAAAAAAAB",
        "AAEFgQIDBYQAAACfbWRhdAAAAJMoAa8Ech8A8VA9Qvde/z/+b//330scZ46Cr3OcPJ07OFFEYk1D8QMOj1R3+PAJ",
        "ZhoidFF+BPDupXnO4mi0x4c7RAl3ZLIhb37or27tOb9A36nQdGSsXIMCpXJpngFzrjErMmK3xD20urtQNJoiz/w6",
        "Ywf4IqxdsCyC2gDQBwD+8rhzmBAcAHTIIyODuxJPakEaWMA=",
    );
    const GRID: &str = concat!(
        "AAAAHGZ0eXBoZWljAAAAAG1pZjFoZWljbWlhZgAAAbFtZXRhAAAAAAAAACFoZGxyAAAAAAAAAABwaWN0AAAAAAAA",
        "AAAAAAAAAAAAADRpbG9jAAAAAERAAAIAAQAAAAAB1QABAAAAAAAAAEAAAgAAAAACFQABAAAAAAAAAAgAAAA4aWlu",
        "ZgAAAAAAAgAAABVpbmZlAgAAAQABAABodmMxAAAAABVpbmZlAgAAAAACAABncmlkAAAAAA5waXRtAAAAAAACAAAA",
        "8GlwcnAAAADLaXBjbwAAAHhodmNDAQNwAAAAkAAAAAAAHvAA/P34+AAADwNgAAEAGEABDAH//wNwAAADAJAAAAMA",
        "AAMAHroCQGEAAQArQgEBA3AAAAMAkAAAAwAAAwAeoCCBBZbqSSmubgIaDAgAAAMAyAAAAwAIQGIAAQAHRAHBcrAi",
        "QAAAABNjb2xybmNseAABAA0ABoAAAAAUaXNwZQAAAAAAAABAAAAAQAAAABBwaXhpAAAAAAMICAgAAAAUaXNwZQAA",
        "AAAAAAAjAAAAFwAAAB1pcG1hAAAAAAAAAAIAAQSBAgMEAAIDAgUEAAAAGmlyZWYAAAAAAAAADmRpbWcAAgABAAEA",
        "AABQbWRhdAAAADwoAa8EeDwTdyrfwtK//66Lf/+QBmK5z9z/Z//ixq3/u4aoos/+33+jfTZfY/iM8r8f7dvIn0k5",
        "h/ykf4AAAAAAACMAFw==",
    );

    #[test]
    fn opaque_originals_require_complete_local_image_data() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let heic = STANDARD.decode(CROPPED).unwrap();
        let grid = STANDARD.decode(GRID).unwrap();
        for (bytes, mime) in [
            (bmp(35, 23), "image/bmp"),
            (tiff(), "image/tiff"),
            (heic.clone(), "image/heic"),
            (grid.clone(), "image/heic"),
        ] {
            let got = inspect(&bytes, 64_000_000).expect(mime);
            assert_eq!((got.mime, got.width, got.height), (mime, 35, 23));
            for cut in 0..bytes.len() {
                assert!(inspect(&bytes[..cut], 64_000_000).is_none(), "{mime} {cut}");
            }
        }
        let mut multipage = tiff();
        multipage[106] = 8;
        assert!(inspect(&multipage, 64_000_000).is_none());
        let mut external = heic.clone();
        external[88] = 1;
        assert!(inspect(&external, 64_000_000).is_none());
        let mut sequence = heic;
        sequence[8..12].copy_from_slice(b"hevc");
        assert!(inspect(&sequence, 64_000_000).is_none());
        let mut broken_grid = grid;
        let reference = broken_grid.windows(4).position(|b| b == b"dimg").unwrap();
        broken_grid[reference + 9] = 7;
        assert!(inspect(&broken_grid, 64_000_000).is_none());
    }

    #[test]
    fn still_bounds_follow_both_sides_in_either_orientation() {
        for (w, h, allowed) in [
            (11, 11, true),
            (11, 10, false),
            (10, 11, false),
            (2200, 11, true),
            (11, 2201, false),
            (2159, 3839, true),
            (3840, 2160, false),
            (2160, 3840, false),
        ] {
            assert_eq!(
                inspect(&bmp(w, h), 64_000_000).is_some(),
                allowed,
                "BMP {w} by {h}"
            );
        }
        for (w, h, allowed) in [
            (3840, 2160, true),
            (4320, 7680, true),
            (7681, 40, false),
            (4321, 4321, false),
        ] {
            let mut data = Cursor::new(Vec::new());
            DynamicImage::new_luma8(w, h)
                .write_to(&mut data, ImageFormat::Png)
                .unwrap();
            assert_eq!(
                inspect(data.get_ref(), 64_000_000).is_some(),
                allowed,
                "PNG {w} by {h}"
            );
        }
    }

    #[test]
    fn animation_and_damaged_payloads_cannot_pass_as_stills() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        // Two 19 x 37 frames, then a valid still with "acTL" in a text chunk.
        let apng = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAABMAAAAlCAAAAACFGI2gAAAACGFjVEwAAAACAAAAAPONk3AAAAAaZmNUTAAAAAAAAAATAAAAJQAAAAAAAAAAAAEACgAAPzBW1gAAAA9JREFUeJxjYBgFo2B4AwAC5AABdkwnYwAAABpmY1RMAAAAAQAAABMAAAAlAAAAAAAAAAAAAQAKAACkQ7wCAAAAF2ZkQVQAAAACeJxj+I8JGEbFRsWGkRgAVCK8YH2BhoQAAAAASUVORK5CYII=").unwrap();
        let mut png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAABMAAAAlCAAAAACFGI2gAAAACXRFWHRub3RlAGFjVExV5Hv3AAAAD0lEQVR4nGNgGAWjYHgDAALkAAF2TCdjAAAAAElFTkSuQmCC").unwrap();
        assert!(inspect(&png, 703).is_some());
        assert!(inspect(&apng, 703).is_none());
        assert!(inspect(&crate::media_normalize::fixtures::gif(2, 19, 37), 703).is_none());

        let mut webp = encoded(ImageFormat::WebP, 19, 37);
        let mut header =
            b"VP8X\x0a\0\0\0\x02\0\0\0\x12\0\0\x24\0\0ANIM\x06\0\0\0\0\0\0\0\0\0ANMF".to_vec();
        header.extend((webp.len() as u32 + 4).to_le_bytes());
        header.extend([0, 0, 0, 0, 0, 0, 18, 0, 0, 36, 0, 0, 50, 0, 0, 0]);
        webp.splice(12..12, header);
        let len = webp.len() as u32 - 8;
        webp[4..8].copy_from_slice(&len.to_le_bytes());
        assert!(inspect(&webp, 703).is_none());
        webp[20] = 0;
        assert!(inspect(&webp, 703).is_none());
        *png.last_mut().unwrap() ^= 1;
        assert!(inspect(&png, 703).is_none(), "bad IEND checksum");
        let mut jpeg = encoded(ImageFormat::Jpeg, 19, 37);
        let sos = jpeg.windows(2).position(|b| b == [0xff, 0xda]).unwrap();
        let first = sos + 2 + usize::from(jpeg[sos + 3]);
        jpeg.drain(first..jpeg.len() - 2);
        assert!(inspect(&jpeg, 703).is_none(), "empty JPEG scan");
    }

    #[test]
    fn heic_metadata_must_describe_the_local_primary_image() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        // 64 x 64 quadrants and synthetic Exif tags, decoded separately by libheif.
        let mut bytes = STANDARD
            .decode(concat!(
        "AAAAHGZ0eXBoZWljAAAAAG1pZjFoZWljbWlhZgAAAZdtZXRhAAAAAAAAACFoZGxyAAAAAAAAAABwaWN0AAAAAAAA",
        "AAAAAAAAAAAAADRpbG9jAAAAAERAAAIAAQAAAAABuwABAAAAAAAAAEAAAgAAAAAB+wABAAAAAAAAAHYAAAA4aWlu",
        "ZgAAAAAAAgAAABVpbmZlAgAAAAABAABodmMxAAAAABVpbmZlAgAAAQACAABFeGlmAAAAAA5waXRtAAAAAAABAAAA",
        "1mlwcnAAAAC3aXBjbwAAAHhodmNDAQNwAAAAkAAAAAAAHvAA/P34+AAADwNgAAEAGEABDAH//wNwAAADAJAAAAMA",
        "AAMAHroCQGEAAQArQgEBA3AAAAMAkAAAAwAAAwAeoCCBBZbqSSmubgIaDAgAAAMAyAAAAwAIQGIAAQAHRAHBcrAi",
        "QAAAABNjb2xybmNseAABAA0ABoAAAAAUaXNwZQAAAAAAAABAAAAAQAAAABBwaXhpAAAAAAMICAgAAAAXaXBtYQAA",
        "AAAAAAABAAEEgQIDBAAAABppcmVmAAAAAAAAAA5jZHNjAAIAAQABAAAAvm1kYXQAAAA8KAGvBHg8E3cq38LSv/+u",
        "i3//kAZiuc/c/2f/4sat/7uGqKLP/t9/o302X2P4jPK/H+3byJ9JOYf8pH+AAAAABkV4aWYAAE1NACoAAAAIAAQB",
        "DgACAAAAFAAAAD4BDwACAAAADAAAAFIBEgADAAAAAQABAAABMQACAAAADQAAAF4AAAAAU3ludGhldGljIHF1YWRy",
        "YW50cwBIRVIgZml4dHVyZQBlbmNvZGVyIHRlc3QAAA==",
        ))
            .unwrap();
        let got = inspect(&bytes, 4096).expect("original with Exif");
        assert_eq!((got.mime, got.width, got.height), ("image/heic", 64, 64));
        let reference = bytes.windows(4).position(|b| b == b"cdsc").unwrap();
        bytes[reference + 9] = 3;
        assert!(inspect(&bytes, 4096).is_none());
    }

    #[test]
    fn a_large_header_does_not_substitute_for_its_payload() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        // Both use a 19 x 37 payload, but declare 7680 x 4320. The PNG CRC is valid.
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAHgAAABDgCAAAAACT+ktPAAAACXRFWHRub3RlAGFjVExV5Hv3AAAAD0lEQVR4nGNgGAWjYHgDAALkAAF2TCdjAAAAAElFTkSuQmCC").unwrap();
        assert!(inspect(&png, 64_000_000).is_none(), "forged PNG size");
        let mut jpeg = encoded(ImageFormat::Jpeg, 19, 37);
        let sof = jpeg.windows(2).position(|s| s == [0xff, 0xc0]).unwrap();
        jpeg[sof + 5..sof + 7].copy_from_slice(&4320u16.to_be_bytes());
        jpeg[sof + 7..sof + 9].copy_from_slice(&7680u16.to_be_bytes());
        assert!(inspect(&jpeg, 64_000_000).is_none(), "forged JPEG size");
    }

    #[test]
    fn contradictory_layout_and_color_flags_are_omitted() {
        let mut webp = encoded(ImageFormat::WebP, 19, 37);
        // A standalone ALPH plane may accompany lossy VP8 only.
        let extra = b"VP8X\x0a\0\0\0\x10\0\0\0\x12\0\0\x24\0\0ALPH\x02\0\0\0\x01\0";
        webp.splice(12..12, extra.iter().copied());
        let len = webp.len() as u32 - 8;
        webp[4..8].copy_from_slice(&len.to_le_bytes());
        assert!(inspect(&webp, 703).is_none(), "duplicate alpha encoding");
        let mut tif = tiff();
        tif[66..68].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(
            inspect(&tif, 805).is_none(),
            "unknown TIFF photometric interpretation"
        );
        let mut bitmap = bmp(35, 23);
        bitmap[30] = 3;
        assert!(inspect(&bitmap, 805).is_none(), "missing BMP bit masks");
    }
}
