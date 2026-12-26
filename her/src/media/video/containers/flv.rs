//! FLV v1 with onMetaData, Sorenson Spark or AVC, and optional audio.
use super::{avc_config, avc_sample, be16, take, Timeline, Video};

fn uint(b: &[u8]) -> u32 {
    b.iter().fold(0, |v, &c| v << 8 | u32::from(c))
}

fn string<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let size = be16(take(bytes, 2)?)?;
    take(bytes, size.into())
}

struct Metadata {
    width: u32,
    height: u32,
    duration_ms: u64,
    codec: u8,
}

fn metadata(mut bytes: &[u8], size: usize, cancelled: &dyn Fn() -> bool) -> Option<Metadata> {
    bytes = bytes.strip_prefix(b"\x02\x00\x0aonMetaData\x08")?;
    let count = uint(take(&mut bytes, 4)?);
    let (mut width, mut height, mut duration, mut codec) = (None, None, None, None);
    for _ in 0..count {
        if cancelled() {
            return None;
        }
        let key = string(&mut bytes)?;
        let value = match take(&mut bytes, 1)?[0] {
            0 => f64::from_be_bytes(take(&mut bytes, 8)?.try_into().ok()?),
            1 => {
                take(&mut bytes, 1)?;
                continue;
            }
            2 => {
                string(&mut bytes)?;
                continue;
            }
            _ => return None,
        };
        if !value.is_finite() {
            return None;
        }
        let slot = match key {
            b"duration" => &mut duration,
            b"width" => &mut width,
            b"height" => &mut height,
            b"videocodecid" => &mut codec,
            b"filesize" if value != size as f64 => return None,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    let (width, height, duration, codec) = (width?, height?, duration?, codec?);
    if bytes != [0, 0, 9]
        || !(2.0..=7200.0).contains(&duration)
        || width.fract() != 0.0
        || height.fract() != 0.0
        || !matches!(codec, 2.0 | 7.0)
    {
        return None;
    }
    let ms = duration * 1000.0;
    if (ms - ms.round()).abs() > 0.000_001 {
        return None;
    }
    Some(Metadata {
        width: width as u32,
        height: height as u32,
        duration_ms: ms.round() as u64,
        codec: codec as u8,
    })
}

// Sorenson's 17-bit picture start, version and temporal reference precede
// a 3-bit size code. Explicit dimensions start at bit 33.
fn spark(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 6 || be16(bytes)? != 0 || !matches!(bytes[2] >> 2, 32 | 33) {
        return None;
    }
    let size = match ((bytes[3] & 3) << 1) | (bytes[4] >> 7) {
        0 => {
            let pair = uint(bytes.get(4..7)?) >> 7;
            (pair >> 8 & 255, pair & 255)
        }
        1 => {
            let pair = (uint(bytes.get(4..8)?) << 1) | (u32::from(*bytes.get(8)?) >> 7);
            (pair >> 16, pair & 65535)
        }
        2 => (352, 288),
        3 => (176, 144),
        4 => (128, 96),
        5 => (320, 240),
        6 => (160, 120),
        _ => return None,
    };
    Some(size)
}

fn tag<'a>(bytes: &mut &'a [u8]) -> Option<(u8, u64, &'a [u8])> {
    let header = take(bytes, 11)?;
    let size = uint(&header[1..4]);
    let time = uint(&header[4..7]) | u32::from(header[7]) << 24;
    let body = take(bytes, size as usize)?;
    if header[8..] != [0; 3] || size < 2 || uint(take(bytes, 4)?) != 11 + size {
        return None;
    }
    Some((header[0], time.into(), body))
}

pub(super) fn inspect(mut bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Video> {
    let size = bytes.len();
    let header = take(&mut bytes, 13)?;
    if &header[..4] != b"FLV\x01"
        || !matches!(header[4], 1 | 5)
        || header[5..] != [0, 0, 0, 9, 0, 0, 0, 0]
    {
        return None;
    }
    let (18, 0, script) = tag(&mut bytes)? else {
        return None;
    };
    let meta = metadata(script, size, cancelled)?;
    let mut timeline = Timeline::default();
    let mut avc = None;
    let mut ended = false;
    let mut audio = false;
    let mut last_dts = 0;
    while !bytes.is_empty() {
        if cancelled() {
            return None;
        }
        let (kind, dts, body) = tag(&mut bytes)?;
        if dts > meta.duration_ms {
            return None;
        }
        if kind == 8 {
            audio = true;
            continue;
        }
        let frame = body[0] >> 4;
        if kind != 9
            || ended
            || dts < last_dts
            || !matches!(frame, 1 | 2)
            || body[0] & 15 != meta.codec
        {
            return None;
        }
        last_dts = dts;
        let pts = if meta.codec == 2 {
            if spark(&body[1..])? != (meta.width, meta.height) {
                return None;
            }
            dts
        } else {
            let data = body.get(5..)?;
            let offset = (uint(&body[2..5]) as i32) << 8 >> 8;
            match body[1] {
                0 if avc.is_none() && frame == 1 && offset == 0 => {
                    avc = Some(avc_config(data, meta.width, meta.height)?);
                    continue;
                }
                1 => avc_sample(data, avc?, cancelled)?,
                2 if data.is_empty() && offset == 0 => {
                    ended = true;
                    continue;
                }
                _ => return None,
            }
            dts.checked_add_signed(offset.into())?
        };
        if timeline.frames == 0 && frame != 1 {
            return None;
        }
        timeline.push(pts);
    }
    if audio != (header[4] == 5) {
        return None;
    }
    timeline.verify(meta.duration_ms)?;
    Some(Video {
        mime: "video/x-flv",
        width: meta.width,
        height: meta.height,
        duration_ms: meta.duration_ms,
        frames: timeline.frames,
    })
}
