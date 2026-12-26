//! Non-fragmented MP4 and QuickTime movies. Walk only the known container
//! levels. Data references, sample tables and clocks must agree on every track.
use super::{
    containers::{avc_config, avc_sample, Bits},
    Video,
};
use std::collections::{BTreeMap, BTreeSet};

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.get(offset..)?.first_chunk()?))
}

fn half(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u16::from_be_bytes(*bytes.get(offset..)?.first_chunk()?) as u32)
}

fn number(bytes: &[u8], offset: usize, wide: bool) -> Option<u64> {
    if wide {
        Some(u64::from_be_bytes(*bytes.get(offset..)?.first_chunk()?))
    } else {
        Some(word(bytes, offset)? as u64)
    }
}

type Atom<'a> = (&'a [u8; 4], &'a [u8]);
struct Boxes<'a>(Vec<Atom<'a>>);

impl<'a> Boxes<'a> {
    fn parse(mut rest: &'a [u8]) -> Option<Self> {
        let mut entries = Vec::new();
        while !rest.is_empty() {
            let name = rest.get(4..)?.first_chunk()?;
            if entries.len() == 1024
                || matches!(
                    name,
                    b"rmra" | b"rdrf" | b"tref" | b"mvex" | b"cmov" | b"sinf" | b"stz2" | b"cslg"
                )
            {
                return None;
            }
            let (header, size) = match word(rest, 0)? {
                0 if name == b"mdat" => (8, rest.len()),
                1 => (16, usize::try_from(number(rest, 8, true)?).ok()?),
                n => (8, n as usize),
            };
            entries.push((name, rest.get(header..size)?));
            rest = &rest[size..];
        }
        Some(Self(entries))
    }

    fn optional(&self, name: &[u8; 4]) -> Option<Option<&'a [u8]>> {
        let mut found = self.0.iter().filter(|(kind, _)| *kind == name);
        let body = found.next().map(|entry| entry.1);
        found.next().is_none().then_some(body)
    }

    fn one(&self, name: &[u8; 4]) -> Option<&'a [u8]> {
        self.optional(name)?
    }

    fn children(&self, name: &[u8; 4]) -> Option<Self> {
        Self::parse(self.one(name)?)
    }

    fn single_entry(&self, name: &[u8; 4]) -> Option<Atom<'a>> {
        let body = self.one(name)?.strip_prefix(&[0, 0, 0, 0, 0, 0, 0, 1])?;
        let entries = Self::parse(body)?;
        let [entry] = entries.0.as_slice() else {
            return None;
        };
        Some(*entry)
    }

    // File tags may be embedded. Item stores and reference movies are outside
    // the supported presentation, even if a playable track also exists.
    fn tags(&self) -> Option<()> {
        if let Some(user) = self.optional(b"udta")? {
            let tags = Self::parse(user)?;
            if let Some(meta) = tags.optional(b"meta")? {
                tag_list(meta)?;
            }
        }
        if let Some(meta) = self.optional(b"meta")? {
            tag_list(meta)?;
        }
        Some(())
    }
}

fn tag_list(meta: &[u8]) -> Option<()> {
    let tags = Boxes::parse(meta.strip_prefix(&[0; 4])?)?;
    tags.0
        .iter()
        .all(|(key, _)| matches!(*key, b"keys" | b"ilst" | b"hdlr" | b"free"))
        .then_some(())
}

fn mime(brand: &[u8], cancelled: &dyn Fn() -> bool) -> Option<&'static str> {
    let mp4 = |key: &[u8]| {
        matches!(
            key,
            b"isom" | b"mp41" | b"mp42" | b"avc1" | b"M4V " | [b'i', b's', b'o', b'2'..=b'9']
        )
    };
    let primary = brand.get(..4)?;
    let mov = primary == b"qt  ";
    if !mov && !mp4(primary) {
        return None;
    }
    let (compat, trailing) = brand.get(8..)?.as_chunks::<4>();
    for (i, key) in compat.iter().enumerate() {
        if (i.is_multiple_of(1024) && cancelled())
            || matches!(
                key,
                b"heic" | b"heix" | b"mif1" | b"avif" | b"avis" | b"msf1"
            )
            || (!mov && key == b"qt  ")
            || (mov && mp4(key))
        {
            return None;
        }
    }
    trailing
        .is_empty()
        .then_some(if mov { "video/quicktime" } else { "video/mp4" })
}

pub(super) fn inspect(bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Video> {
    let top = Boxes::parse(bytes)?;
    if top.0.first()?.0 != b"ftyp" {
        return None;
    }
    let mime = mime(top.one(b"ftyp")?, cancelled)?;
    let movie = top.children(b"moov")?;
    movie.tags()?;
    let header = movie.one(b"mvhd")?;
    let clock = Clock::read(header, 100)?;
    let duration_ms = clock.millis()?;
    let tail = header.get(header.len() - 80..)?;
    if word(tail, 0)? != 1 << 16 {
        return None;
    }
    let rotated = swap_axes(&tail[16..])?;

    // One byte per actual input byte. A sample consumes its extent once,
    // including across tracks and across separate mdat boxes.
    let mut available = vec![false; bytes.len()];
    for (kind, body) in top.0 {
        match kind {
            b"mdat" => {
                let start = body.as_ptr() as usize - bytes.as_ptr() as usize;
                available[start..start + body.len()].fill(true);
            }
            b"ftyp" | b"moov" | b"free" | b"skip" | b"wide" => {}
            _ => return None,
        }
    }
    let mut ids = BTreeSet::new();
    let mut longest = 0;
    let mut video = None;
    for &(kind, body) in &movie.0 {
        if kind != b"trak" {
            continue;
        }
        if cancelled() {
            return None;
        }
        let track = Boxes::parse(body)?;
        track.tags()?;
        let header = track.one(b"tkhd")?;
        let wide = version(header)?;
        let offset = if wide { 20 } else { 12 };
        let id = word(header, offset)?;
        let ticks = number(header, offset + 8, wide)?;
        if header.len() != if wide { 96 } else { 84 } || id == 0 || !ids.insert(id) || ticks == 0 {
            return None;
        }
        longest = longest.max(ticks);
        let media = track.children(b"mdia")?;
        let media_clock = Clock::read(media.one(b"mdhd")?, 24)?;
        let info = media.children(b"minf")?;
        let (reference, flags) = info.children(b"dinf")?.single_entry(b"dref")?;
        if !matches!(reference, b"url " | b"alis") || flags != [0, 0, 0, 1] {
            return None;
        }
        let table = info.children(b"stbl")?;
        let (name, entry) = table.single_entry(b"stsd")?;
        if half(entry, 6)? != 1 {
            return None;
        }
        let handler = media.one(b"hdlr")?.get(..24)?;
        let visual = match &handler[8..12] {
            b"vide" if video.is_none() && header[3] & 1 != 0 => {
                let matrix = &header[header.len() - 44..];
                let w = half(entry, 24)?;
                let h = half(entry, 26)?;
                if w == 0
                    || h == 0
                    || word(matrix, 36)? != w << 16
                    || word(matrix, 40)? != h << 16
                    || info.one(b"vmhd")?.len() != 12
                {
                    return None;
                }
                let (width, height) = if rotated ^ swap_axes(matrix)? {
                    (h, w)
                } else {
                    (w, h)
                };
                let codec = Codec::video(name, entry, w, h)?;
                Some((codec, width, height))
            }
            b"soun" if info.one(b"smhd")?.len() == 8 => {
                audio(name, entry)?;
                None
            }
            _ => return None,
        };
        let frames = samples(
            &table,
            bytes,
            &mut available,
            visual.map(|v| v.0),
            cancelled,
        )?;
        let origin = edit_origin(&track, ticks)?;
        let first = if visual.is_some() { origin } else { 0 };
        verify_timing(&table, frames, media_clock.ticks, first, cancelled)?;
        let actual = Clock {
            ticks: media_clock.ticks.checked_sub(origin - first)?,
            scale: media_clock.scale,
        };
        // Movie ticks can quantize the media clock by less than one tick.
        if actual.ticks > 7200 * actual.scale
            || (actual.ticks as u128 * clock.scale as u128)
                .abs_diff(ticks as u128 * actual.scale as u128)
                >= actual.scale as u128
        {
            return None;
        }
        if let Some((_, width, height)) = visual {
            video = Some(Video {
                mime,
                width,
                height,
                duration_ms: duration_ms.max(actual.millis()?),
                frames: frames as u64,
            });
        }
    }
    if longest != clock.ticks {
        return None;
    }
    video
}

// Both movie and track matrices use signed 16.16 entries and a 2.30
// homogeneous coordinate. Translation has no effect on pixel dimensions.
fn swap_axes(matrix: &[u8]) -> Option<bool> {
    if word(matrix, 8)? != 0 || word(matrix, 20)? != 0 || word(matrix, 32)? != 1 << 30 {
        return None;
    }
    let a = word(matrix, 0)? as i32;
    let b = word(matrix, 4)? as i32;
    let c = word(matrix, 12)? as i32;
    let d = word(matrix, 16)? as i32;
    match (a, b, c, d) {
        (_, 0, 0, _) if a.unsigned_abs() == 1 << 16 && d == a => Some(false),
        (0, _, _, 0) if b.unsigned_abs() == 1 << 16 && c == -b => Some(true),
        _ => None,
    }
}

struct Clock {
    ticks: u64,
    scale: u64,
}

fn version(bytes: &[u8]) -> Option<bool> {
    match bytes.first()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

impl Clock {
    fn read(header: &[u8], size: usize) -> Option<Self> {
        let wide = version(header)?;
        let at = if wide { 20 } else { 12 };
        let scale = word(header, at)? as u64;
        let ticks = number(header, at + 4, wide)?;
        (header.len() == size + if wide { 12 } else { 0 }
            && header[1..4] == [0; 3]
            && scale > 0
            && ticks > 0
            && ticks != if wide { u64::MAX } else { u32::MAX as u64 })
        .then_some(Self { ticks, scale })
    }

    fn millis(&self) -> Option<u64> {
        (2 * self.scale..=7200 * self.scale)
            .contains(&self.ticks)
            .then(|| (self.ticks * 1000).div_ceil(self.scale))
    }
}

// One forward edit can shift the start of reordered video or discard audio
// priming. Discontinuous, repeated and rate-adjusted timelines are ambiguous.
fn edit_origin(track: &Boxes<'_>, ticks: u64) -> Option<u64> {
    let Some(edits) = track.optional(b"edts")? else {
        return Some(0);
    };
    let list = Boxes::parse(edits)?.one(b"elst")?;
    let wide = version(list)?;
    let entry = rows(list, if wide { 20 } else { 12 }, true)?;
    let origin = number(entry, if wide { 8 } else { 4 }, wide)?;
    (word(list, 4)? == 1
        && number(entry, 0, wide)? == ticks
        && word(entry, entry.len() - 4)? == 1 << 16
        && origin
            <= if wide {
                i64::MAX as u64
            } else {
                i32::MAX as u64
            })
    .then_some(origin)
}

fn rows(body: &[u8], size: usize, version_one: bool) -> Option<&[u8]> {
    let entries = body.get(8..)?;
    let flags = word(body, 0)?;
    ((flags == 0 || (version_one && flags == 1 << 24))
        && !entries.is_empty()
        && (word(body, 4)? as usize).checked_mul(size)? == entries.len())
    .then_some(entries)
}

fn samples(
    table: &Boxes<'_>,
    bytes: &[u8],
    available: &mut [bool],
    codec: Option<Codec>,
    cancelled: &dyn Fn() -> bool,
) -> Option<usize> {
    let sizes = table.one(b"stsz")?;
    let fixed = word(sizes, 4)? as usize;
    let count = word(sizes, 8)? as usize;
    if word(sizes, 0)? != 0
        || count == 0
        || count > bytes.len()
        || sizes.len() != 12 + if fixed == 0 { 4 * count } else { 0 }
    {
        return None;
    }
    if let Some(sync) = table.optional(b"stss")? {
        let mut last = 0;
        for (i, row) in rows(sync, 4, false)?.as_chunks::<4>().0.iter().enumerate() {
            let index = word(row, 0)? as usize;
            if index <= last || index > count || (i.is_multiple_of(1024) && cancelled()) {
                return None;
            }
            last = index;
        }
    }
    let (offsets, stride) = match (table.optional(b"stco")?, table.optional(b"co64")?) {
        (Some(body), None) => (body, 4),
        (None, Some(body)) => (body, 8),
        _ => return None,
    };
    let mut mapping = rows(table.one(b"stsc")?, 12, false)?
        .as_chunks::<12>()
        .0
        .iter()
        .peekable();
    let mut per_chunk = 0;
    let mut used = 0;
    for (chunk, row) in rows(offsets, stride, false)?
        .chunks_exact(stride)
        .enumerate()
    {
        if let Some(run) = mapping.next_if(|r| word(*r, 0) == Some(chunk as u32 + 1)) {
            per_chunk = word(run, 4)? as usize;
            if word(run, 8)? != 1 {
                return None;
            }
        }
        if per_chunk == 0 || per_chunk > count - used {
            return None;
        }
        let mut pos = usize::try_from(number(row, 0, stride == 8)?).ok()?;
        for i in used..used + per_chunk {
            if i.is_multiple_of(1024) && cancelled() {
                return None;
            }
            let size = if fixed != 0 {
                fixed
            } else {
                word(sizes, 12 + 4 * i)? as usize
            };
            let end = pos.checked_add(size)?;
            let extent = available.get_mut(pos..end)?;
            if size == 0 || extent.contains(&false) {
                return None;
            }
            extent.fill(false);
            match codec {
                Some(Codec::Avc(n)) => avc_sample(&bytes[pos..end], n, cancelled)?,
                Some(Codec::Hevc(n)) => hevc_sample(&bytes[pos..end], n, cancelled)?,
                None => {}
            }
            pos = end;
        }
        used += per_chunk;
    }
    (used == count && mapping.next().is_none()).then_some(count)
}

// Consume composition and decode runs together. Only gaps waiting for
// reordered frames use storage. Every presentation interval must meet
// its neighbors exactly and each run consumes physically verified samples.
fn verify_timing(
    table: &Boxes<'_>,
    count: usize,
    ticks: u64,
    first: u64,
    cancelled: &dyn Fn() -> bool,
) -> Option<()> {
    let composition = table.optional(b"ctts")?;
    let (mut offsets, signed) = match composition {
        Some(body) => (
            rows(body, 8, true)?.as_chunks::<8>().0.iter(),
            version(body)?,
        ),
        None => ([].iter(), false),
    };
    let mut left = if composition.is_some() { 0 } else { count };
    let mut shift = 0i64;
    let mut remaining = count;
    let mut decode = 0i64;
    let mut next = i64::try_from(first).ok()?;
    let mut pending = BTreeMap::new();
    for row in rows(table.one(b"stts")?, 8, false)?.as_chunks::<8>().0 {
        let mut n = word(row, 0)? as usize;
        let delta = word(row, 4)? as i64;
        if n == 0 || delta == 0 {
            return None;
        }
        remaining = remaining.checked_sub(n)?;
        while n > 0 {
            if cancelled() {
                return None;
            }
            if left == 0 {
                let run = offsets.next()?;
                left = word(run, 0)? as usize;
                if left == 0 {
                    return None;
                }
                let value = word(run, 4)?;
                shift = if signed {
                    value as i32 as i64
                } else {
                    value as i64
                };
            }
            let step = left.min(n);
            n -= step;
            left -= step;
            // Each tick delta is u32 and the combined sample count is
            // bounded by the inline byte ceiling, so i64 holds both clocks.
            let start = decode + shift;
            decode += delta * step as i64;
            let end = decode + shift;
            if start < next {
                return None;
            }
            if start == next {
                next = end;
                while let Some(after) = pending.remove(&next) {
                    next = after;
                }
            } else if pending.len() >= 64 || pending.insert(start, end).is_some() {
                return None;
            }
        }
    }
    (remaining == 0
        && left == 0
        && offsets.next().is_none()
        && pending.is_empty()
        && ticks == decode as u64)
        .then_some(())
}

#[derive(Clone, Copy)]
enum Codec {
    Avc(usize),
    Hevc(usize),
}

impl Codec {
    fn video(name: &[u8; 4], entry: &[u8], width: u32, height: u32) -> Option<Self> {
        if half(entry, 40)? != 1 {
            return None;
        }
        let params = Boxes::parse(entry.get(78..)?)?;
        if let Some(aspect) = params.optional(b"pasp")? {
            if aspect.len() != 8 || word(aspect, 0)? == 0 || word(aspect, 0)? != word(aspect, 4)? {
                return None;
            }
        }
        if params.optional(b"clap")?.is_some() {
            return None;
        }
        match name {
            b"avc1" | b"avc3" => Some(Self::Avc(avc_config(params.one(b"avcC")?, width, height)?)),
            b"hvc1" | b"hev1" => Some(Self::Hevc(hevc_config(
                params.one(b"hvcC")?,
                width,
                height,
            )?)),
            _ => None,
        }
    }
}

fn audio(name: &[u8; 4], entry: &[u8]) -> Option<()> {
    let start = match half(entry, 8)? {
        0 => 28,
        1 => 44,
        _ => return None,
    };
    if half(entry, 16)? == 0 || word(entry, 24)? == 0 {
        return None;
    }
    let params = Boxes::parse(entry.get(start..)?)?;
    match name {
        b"mp4a" => {
            let esds = match (params.optional(b"esds")?, params.optional(b"wave")?) {
                (Some(body), None) => body,
                (None, Some(wave)) => Boxes::parse(wave)?.one(b"esds")?,
                _ => return None,
            };
            // Reject descriptors that point at a URL, even with a local dref.
            let mut desc = esds.strip_prefix(&[0, 0, 0, 0, 3])?;
            let mut size = 0usize;
            for _ in 0..4 {
                let byte = *desc.first()?;
                desc = &desc[1..];
                size = (size << 7) | (byte & 127) as usize;
                if byte & 128 == 0 {
                    return (desc.len() == size
                        && size >= 18
                        && desc[2] & 0xe0 == 0
                        && desc[3] == 4)
                        .then_some(());
                }
            }
            None
        }
        b"sowt" | b"twos" | b"lpcm" | b"raw " => Some(()),
        _ => None,
    }
}

// SPS dimensions include the conformance window. Skip the general and
// optional temporal sublayer profiles before reading the coded raster.
fn hevc_size(payload: &[u8]) -> Option<(u32, u32)> {
    let mut bits = Bits::new(payload);
    bits.read(4)?;
    let layers = bits.read(3)?;
    bits.read(1)?;
    for _ in 0..3 {
        bits.read(32)?;
    }
    if layers > 0 {
        let flags = bits.read(16)?;
        for i in 0..layers {
            if flags & (1 << (15 - 2 * i)) != 0 {
                bits.read(32)?;
                bits.read(32)?;
                bits.read(24)?;
            }
            if flags & (1 << (14 - 2 * i)) != 0 {
                bits.read(8)?;
            }
        }
    }
    bits.ue()?;
    let chroma = bits.ue()?;
    if chroma > 3 || (chroma == 3 && bits.read(1)? != 0) {
        return None;
    }
    let mut width = bits.ue()?;
    let mut height = bits.ue()?;
    if bits.read(1)? != 0 {
        let x = if matches!(chroma, 1 | 2) { 2 } else { 1 };
        let y = if chroma == 1 { 2 } else { 1 };
        width = width.checked_sub(bits.ue()?.checked_add(bits.ue()?)?.checked_mul(x)?)?;
        height = height.checked_sub(bits.ue()?.checked_add(bits.ue()?)?.checked_mul(y)?)?;
    }
    Some((width, height))
}

fn hevc_unit<'a>(rest: &mut &'a [u8], prefix: usize) -> Option<(u8, &'a [u8])> {
    let size = rest
        .get(..prefix)?
        .iter()
        .fold(0usize, |n, &b| (n << 8) | b as usize);
    let (unit, tail) = rest.get(prefix..)?.split_at_checked(size)?;
    *rest = tail;
    // One layer, nonzero temporal_id_plus1, no forbidden bit.
    if unit.len() <= 2 || unit[0] & 0x81 != 0 || !(1..=7).contains(&unit[1]) {
        return None;
    }
    Some((unit[0] >> 1, &unit[2..]))
}

pub(super) fn hevc_config(config: &[u8], width: u32, height: u32) -> Option<usize> {
    let mut rest = config.get(23..)?;
    let prefix = (config[21] & 3) as usize + 1;
    if config[0] != 1 || prefix == 3 {
        return None;
    }
    let mut found = 0;
    for _ in 0..config[22] {
        let kind = rest.first()? & 63;
        let count = half(rest, 1)?;
        if !matches!(kind, 32..=34 | 39 | 40) || count != 1 {
            return None;
        }
        rest = rest.get(3..)?;
        let (actual, payload) = hevc_unit(&mut rest, 2)?;
        if actual != kind || (kind == 33 && hevc_size(payload)? != (width, height)) {
            return None;
        }
        if kind <= 34 {
            let bit = 1 << (kind - 32);
            if found & bit != 0 {
                return None;
            }
            found |= bit;
        }
    }
    (rest.is_empty() && found == 7).then_some(prefix)
}

pub(super) fn hevc_sample(
    mut bytes: &[u8],
    length_size: usize,
    cancelled: &dyn Fn() -> bool,
) -> Option<()> {
    let mut picture = false;
    while !bytes.is_empty() {
        if cancelled() {
            return None;
        }
        let (kind, payload) = hevc_unit(&mut bytes, length_size)?;
        match kind {
            0..=9 | 16..=21 => {
                let first = payload[0] & 128 != 0;
                if first == picture {
                    return None;
                }
                picture = true;
            }
            35..=40 => {}
            _ => return None,
        }
    }
    picture.then_some(())
}

#[cfg(test)]
mod tests {
    use super::super::inspect;
    use base64::{engine::general_purpose::STANDARD, Engine};

    #[test]
    fn variable_frame_movie_uses_local_samples_and_real_presentation_time() {
        let mut file = STANDARD
            .decode(include_str!("../../../tests/fixtures/visual/sample.mp4.b64").trim())
            .unwrap();
        let read = |bytes: &[u8]| inspect(bytes, 64 * 48, &|| false);
        let put = |bytes: &mut [u8], offset: usize, value: u32| {
            bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        };

        // Turn the fixture a quarter turn. Shift all presentation timestamps
        // and the edit origin together, keeping twelve complete samples.
        for (index, value) in [0, 1 << 16, 0, (-1i32) << 16, 0].into_iter().enumerate() {
            put(&mut file, 5194 + 4 * index, value as u32);
        }
        put(&mut file, 5266, 2048);
        // Replace the single stts run with six 1/8 s and six 3/8 s frames.
        // The movie is after the media data so chunk offsets stay unchanged.
        let tables = [
            32,
            u32::from_be_bytes(*b"stts"),
            0,
            2,
            6,
            2048,
            6,
            6144,
            24,
            u32::from_be_bytes(*b"ctts"),
            0,
            1,
            12,
            2048,
        ];
        file.splice(5614..5638, tables.into_iter().flat_map(u32::to_be_bytes));
        for start in [5022, 5138, 5274, 5359, 5423] {
            let size = u32::from_be_bytes(file[start..start + 4].try_into().unwrap());
            put(&mut file, start, size + 32);
        }
        let video = read(&file).expect("rotated variable-rate movie");
        assert_eq!(video.frames, 12);
        assert_eq!(
            (video.width, video.height, video.duration_ms),
            (48, 64, 3000)
        );
        // The same movie with a conflicting duration, displaced edit, missing
        // sample, chunk outside mdat, or external audio reference.
        for (offset, value) in [(5054, 2999), (5266, 0), (5662, 11), (5806, 20), (6131, 0)] {
            let mut invalid = file.clone();
            put(&mut invalid, offset, value);
            assert!(read(&invalid).is_none(), "field at {offset}");
        }

        // At this clock 49152 ticks are just under two seconds. Neither
        // rounding the movie timescale nor the longer audio can qualify it.
        put(&mut file, 5174, 2000);
        put(&mut file, 5262, 2000);
        put(&mut file, 5302, 24_577);
        assert!(read(&file).is_none());
    }
}
