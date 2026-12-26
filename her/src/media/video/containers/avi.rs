//! Classic single-RIFF AVI. Follow the interleaved chunks, comparing the
//! optional index in lockstep so it cannot redirect or retime a frame.
use super::{le16, le32, take, Video};

fn chunk<'a>(bytes: &mut &'a [u8], cancelled: &dyn Fn() -> bool) -> Option<(&'a [u8], &'a [u8])> {
    if cancelled() {
        return None;
    }
    let header = take(bytes, 8)?;
    let n = le32(header, 4)? as usize;
    let body = take(bytes, n)?;
    take(bytes, n % 2)?;
    Some((&header[..4], body))
}

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    MotionJpeg,
    Mpeg4,
    Audio,
}

struct Stream {
    codec: Codec,
    scale: u64,
    rate: u64,
    length: u64,
    sample_size: u64,
    samples: u64,
}

fn stream(
    mut list: &[u8],
    width: u32,
    height: u32,
    cancelled: &dyn Fn() -> bool,
) -> Option<Stream> {
    let (b"strh", h) = chunk(&mut list, cancelled)? else {
        return None;
    };
    let (b"strf", f) = chunk(&mut list, cancelled)? else {
        return None;
    };
    if h.len() != 56 || le32(h, 8)? & 1 != 0 || le32(h, 28)? != 0 {
        return None;
    }
    let scale = u64::from(le32(h, 20)?);
    let rate = u64::from(le32(h, 24)?);
    let length = u64::from(le32(h, 32)?);
    let sample_size = u64::from(le32(h, 44)?);
    if scale == 0 || rate == 0 || length == 0 || length * scale > 7200 * rate {
        return None;
    }
    let codec = match &h[..4] {
        b"vids"
            if sample_size == 0
                && f.len() >= 40
                && le32(f, 0)? as usize == f.len()
                && le32(f, 4)? == width
                && le32(f, 8)? == height
                && le16(f, 12)? == 1
                && h[4..8] == f[16..20] =>
        {
            match &h[4..8] {
                b"MJPG" => Codec::MotionJpeg,
                b"FMP4" | b"XVID" | b"DIVX" => Codec::Mpeg4,
                _ => return None,
            }
        }
        b"auds" if f.len() >= 16 && le16(f, 0)? != 0 && le16(f, 2)? != 0 && le32(f, 4)? != 0 => {
            Codec::Audio
        }
        _ => return None,
    };
    while !list.is_empty() {
        match chunk(&mut list, cancelled)? {
            (b"JUNK" | b"strn", _) => (),
            (b"vprp", data) if le32(data, 24)? == width && le32(data, 28)? == height => (),
            _ => return None,
        }
    }
    Some(Stream {
        codec,
        scale,
        rate,
        length,
        sample_size,
        samples: 0,
    })
}

pub(super) fn inspect(mut bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Video> {
    let (b"RIFF", riff) = chunk(&mut bytes, cancelled)? else {
        return None;
    };
    if !bytes.is_empty() {
        return None;
    }
    let mut body = riff.strip_prefix(b"AVI ")?;
    let (b"LIST", header) = chunk(&mut body, cancelled)? else {
        return None;
    };
    let mut lists = header.strip_prefix(b"hdrl")?;
    let (b"avih", main) = chunk(&mut lists, cancelled)? else {
        return None;
    };
    if main.len() != 56 || le32(main, 12)? & 0x20 != 0 {
        return None;
    }
    let width = le32(main, 32)?;
    let height = le32(main, 36)?;
    let mut streams = Vec::new();
    while !lists.is_empty() {
        match chunk(&mut lists, cancelled)? {
            (b"LIST", l) if streams.len() < 2 => {
                streams.push(stream(l.strip_prefix(b"strl")?, width, height, cancelled)?)
            }
            (b"JUNK", _) => (),
            _ => return None,
        }
    }
    if streams.len() != le32(main, 24)? as usize
        || streams.iter().filter(|s| s.codec != Codec::Audio).count() != 1
    {
        return None;
    }
    let mut movie = None;
    let mut index = None;
    while !body.is_empty() {
        match chunk(&mut body, cancelled)? {
            (b"LIST", list) if list.starts_with(b"INFO") => {
                let mut tags = &list[4..];
                while !tags.is_empty() {
                    chunk(&mut tags, cancelled)?;
                }
            }
            (b"LIST", list) if movie.is_none() => movie = Some(list.strip_prefix(b"movi")?),
            (b"idx1", data) if index.is_none() && movie.is_some() => index = Some(data),
            (b"JUNK", _) => (),
            _ => return None,
        }
    }
    if index.is_none() && le32(main, 12)? & 0x10 != 0 {
        return None;
    }
    let mut data = movie?;
    let base = data.len() + 4;
    while !data.is_empty() {
        let offset = base - data.len();
        let (id, frame) = chunk(&mut data, cancelled)?;
        if id == b"JUNK" {
            continue;
        }
        // A dropped frame has no independently verifiable presentation.
        if frame.is_empty() {
            return None;
        }
        if let Some(idx) = &mut index {
            let entry = take(idx, 16)?;
            if &entry[..4] != id
                || le32(entry, 4)? & 0x161 != 0
                || le32(entry, 8)? as usize != offset
                || le32(entry, 12)? as usize != frame.len()
            {
                return None;
            }
        }
        let s = streams.get_mut(match &id[..2] {
            b"00" => 0,
            b"01" => 1,
            _ => return None,
        })?;
        match (s.codec, &id[2..]) {
            (Codec::Audio, b"wb") => (),
            (Codec::MotionJpeg, b"dc" | b"db")
                if frame.starts_with(&[0xff, 0xd8])
                    && crate::media::still::jpeg(frame)? == (width, height) =>
            {
                ()
            }
            (Codec::Mpeg4, b"dc")
                if frame.starts_with(&[0, 0, 1])
                    && frame.windows(7).any(|part| part[..4] == [0, 0, 1, 0xb6]) =>
            {
                ()
            }
            _ => return None,
        }
        let len = frame.len() as u64;
        if s.sample_size == 0 {
            s.samples += 1;
        } else if len.is_multiple_of(s.sample_size) {
            s.samples += len / s.sample_size;
        } else {
            return None;
        }
    }
    if index.is_some_and(|i| !i.is_empty()) || streams.iter().any(|s| s.samples != s.length) {
        return None;
    }
    let v = streams.iter().find(|s| s.codec != Codec::Audio)?;
    let ticks = v.samples * v.scale;
    let micros = u64::from(le32(main, 0)?);
    if v.samples != u64::from(le32(main, 16)?)
        || micros == 0
        || (micros * v.rate).abs_diff(1_000_000 * v.scale) > v.rate
        || ticks < 2 * v.rate
    {
        return None;
    }
    Some(Video {
        mime: "video/x-msvideo",
        width,
        height,
        duration_ms: (ticks * 1000).div_ceil(v.rate),
        frames: v.samples,
    })
}
