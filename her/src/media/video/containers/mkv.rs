//! Finite, unlinked Matroska segments. All offsets are local to a sized
//! element. Unknown sizes, transformed tracks and laced blocks are omitted.
use super::super::iso::{hevc_config, hevc_sample};
use super::{avc_config, avc_sample, take, Video};

fn uint(bytes: &[u8]) -> Option<u64> {
    if !(1..=8).contains(&bytes.len()) {
        return None;
    }
    Some(bytes.iter().fold(0, |n, &b| n << 8 | u64::from(b)))
}

fn vint(bytes: &mut &[u8], id: bool) -> Option<u64> {
    let len = bytes.first()?.leading_zeros() as usize + 1;
    let value = uint(take(bytes, len)?)?;
    if id {
        return (len <= 4).then_some(value);
    }
    let mask = (1u64 << (len * 7)) - 1;
    (value & mask != mask).then_some(value & mask)
}

fn element<'a>(bytes: &mut &'a [u8], cancelled: &dyn Fn() -> bool) -> Option<(u64, &'a [u8])> {
    if cancelled() {
        return None;
    }
    let id = vint(bytes, true)?;
    let len = usize::try_from(vint(bytes, false)?).ok()?;
    Some((id, take(bytes, len)?))
}

fn header(mut data: &[u8], cancelled: &dyn Fn() -> bool) -> Option<()> {
    let mut matroska = false;
    while !data.is_empty() {
        match element(&mut data, cancelled)? {
            (0x4282, b"matroska") if !matroska => matroska = true,
            (0x4286 | 0x42f7, [1]) | (0x42f2, [4]) | (0x42f3, [8]) | (0x4287 | 0x4285, [1..=4]) => {
                ()
            }
            (0xbf | 0xec, _) => (),
            _ => return None,
        }
    }
    matroska.then_some(())
}

struct Clock {
    scale: u64,
    end: u64,
}

fn clock(mut data: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Clock> {
    let mut scale = None;
    let mut duration = None;
    while !data.is_empty() {
        match element(&mut data, cancelled)? {
            (0x2ad7b1, v) if scale.is_none() => scale = Some(uint(v)?),
            (0x4489, v) if duration.is_none() => {
                duration = Some(match v.len() {
                    4 => f32::from_be_bytes(v.try_into().ok()?) as f64,
                    8 => f64::from_be_bytes(v.try_into().ok()?),
                    _ => return None,
                })
            }
            // UID, title, muxer, writer, date, checksum and padding. Segment
            // families, previous/next references and chapter links are excluded.
            (0x73a4 | 0x7ba9 | 0x4d80 | 0x5741 | 0x4461 | 0xbf | 0xec, _) => (),
            _ => return None,
        }
    }
    let scale = scale.unwrap_or(1_000_000);
    let ns = duration? * scale as f64;
    if !(2e9..=7_200e9).contains(&ns) || ns.fract() != 0.0 || scale > 1_000_000_000 {
        return None;
    }
    Some(Clock {
        scale,
        end: ns as u64,
    })
}

fn dimensions(mut data: &[u8], cancelled: &dyn Fn() -> bool) -> Option<(u32, u32)> {
    let (mut w, mut h, mut display_w, mut display_h) = (None, None, None, None);
    while !data.is_empty() {
        match element(&mut data, cancelled)? {
            (0xb0, v) if w.is_none() => w = Some(u32::try_from(uint(v)?).ok()?),
            (0xba, v) if h.is_none() => h = Some(u32::try_from(uint(v)?).ok()?),
            (0x54b0, v) if display_w.is_none() => display_w = Some(uint(v)?),
            (0x54ba, v) if display_h.is_none() => display_h = Some(uint(v)?),
            (0x54b2, [0]) | (0x9a | 0x9d | 0x55b0 | 0xec | 0xbf, _) => (),
            _ => return None,
        }
    }
    let (w, h) = (w?, h?);
    if display_w.is_some_and(|n| n != u64::from(w)) || display_h.is_some_and(|n| n != u64::from(h))
    {
        return None;
    }
    Some((w, h))
}

enum Codec {
    Avc(usize),
    Hevc(usize),
    Vp9,
}

struct Track {
    number: u64,
    width: u32,
    height: u32,
    codec: Codec,
    default_ns: Option<u64>,
}

fn tracks(mut data: &[u8], cancelled: &dyn Fn() -> bool) -> Option<(Track, Option<u64>)> {
    let (mut video, mut audio) = (None, None);
    while !data.is_empty() {
        let mut entry = match element(&mut data, cancelled)? {
            (0xae, v) => v,
            (0xec | 0xbf, _) => continue,
            _ => return None,
        };
        let (mut number, mut kind, mut name, mut config, mut size, mut default_ns) =
            (None, None, None, None, None, None);
        let mut has_audio_fields = false;
        while !entry.is_empty() {
            match element(&mut entry, cancelled)? {
                (0xd7, v) if number.is_none() => number = Some(uint(v)?),
                (0x83, v) if kind.is_none() => kind = Some(uint(v)?),
                (0x86, v) if name.is_none() => name = Some(v),
                (0x63a2, v) if config.is_none() => config = Some(v),
                (0xe0, v) if size.is_none() => size = Some(dimensions(v, cancelled)?),
                (0x23e383, v) if default_ns.is_none() => default_ns = Some(uint(v)?),
                (0xb9, [1])
                | (
                    0x73c5 | 0x9c | 0x88 | 0x55aa | 0x55ee | 0x22b59c | 0x22b59d | 0x536e | 0xec
                    | 0xbf,
                    _,
                ) => (),
                (0xe1 | 0x56aa | 0x56bb, _) => has_audio_fields = true,
                _ => return None,
            }
        }
        let number = number?;
        if number == 0 {
            return None;
        }
        match (kind?, name?) {
            (1, id) if video.is_none() && !has_audio_fields => {
                let (width, height) = size?;
                let codec = match id {
                    b"V_MPEG4/ISO/AVC" => Codec::Avc(avc_config(config?, width, height)?),
                    b"V_MPEGH/ISO/HEVC" => Codec::Hevc(hevc_config(config?, width, height)?),
                    b"V_VP9" => Codec::Vp9,
                    _ => return None,
                };
                video = Some(Track {
                    number,
                    width,
                    height,
                    codec,
                    default_ns,
                });
            }
            (2, id) if id.starts_with(b"A_") && audio.is_none() && size.is_none() => {
                audio = Some(number)
            }
            _ => return None,
        }
    }
    let video = video?;
    (audio != Some(video.number)).then_some((video, audio))
}

fn group<'a>(mut data: &'a [u8], cancelled: &dyn Fn() -> bool) -> Option<(&'a [u8], Option<u64>)> {
    let (mut block, mut duration) = (None, None);
    while !data.is_empty() {
        match element(&mut data, cancelled)? {
            (0xa1, v) if block.is_none() => block = Some(v),
            (0x9b, v) if duration.is_none() => duration = Some(uint(v)?),
            (0xfb | 0xbf | 0xec, _) => (),
            _ => return None,
        }
    }
    Some((block?, duration))
}

#[derive(Default)]
struct Timeline {
    first: Option<u64>,
    last_end: u64,
    frames: u64,
    audio: super::Timeline,
}

impl Timeline {
    fn cluster(
        &mut self,
        mut data: &[u8],
        clock: &Clock,
        track: &Track,
        audio: Option<u64>,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<()> {
        let mut base = None;
        while !data.is_empty() {
            let (mut block, duration) = match element(&mut data, cancelled)? {
                (0xe7, v) if base.is_none() => {
                    base = Some(uint(v)?);
                    continue;
                }
                (0xa3, v) => (v, None),
                (0xa0, v) => group(v, cancelled)?,
                (0xa7 | 0xab | 0xec | 0xbf, _) => continue,
                _ => return None,
            };
            let number = vint(&mut block, false)?;
            let delta = i16::from_be_bytes(take(&mut block, 2)?.try_into().ok()?);
            let pts = base?
                .checked_add_signed(delta.into())?
                .checked_mul(clock.scale)?;
            if take(&mut block, 1)?[0] & 0x0e != 0 || block.is_empty() || pts >= clock.end {
                return None;
            }
            if Some(number) == audio {
                self.audio.push(pts);
                continue;
            }
            if number != track.number {
                return None;
            }
            match track.codec {
                Codec::Avc(n) => avc_sample(block, n, cancelled)?,
                Codec::Hevc(n) => hevc_sample(block, n, cancelled)?,
                Codec::Vp9 => {
                    if block[0] >> 3 != 16 || block.len() < 3 {
                        return None;
                    }
                    if block[0] & 4 == 0 {
                        if block.get(1..4)? != [0x49, 0x83, 0x42] {
                            return None;
                        }
                        let dims = u32::from_be_bytes(block.get(4..8)?.try_into().ok()?) << 4
                            | u32::from(*block.get(8)?) >> 4;
                        if (1 + (dims >> 16), 1 + (dims & 0xffff)) != (track.width, track.height) {
                            return None;
                        }
                    } else if self.frames == 0 {
                        return None;
                    }
                }
            }
            let ns = match duration {
                Some(ticks) => ticks.checked_mul(clock.scale)?,
                None => track.default_ns?,
            };
            if ns == 0 {
                return None;
            }
            self.first = Some(self.first.map_or(pts, |start| start.min(pts)));
            self.last_end = self.last_end.max(pts.checked_add(ns)?);
            self.frames += 1;
        }
        Some(())
    }
}

pub(super) fn inspect(mut bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Video> {
    let (0x1a45_dfa3, ebml) = element(&mut bytes, cancelled)? else {
        return None;
    };
    header(ebml, cancelled)?;
    let (0x1853_8067, mut segment) = element(&mut bytes, cancelled)? else {
        return None;
    };
    if !bytes.is_empty() {
        return None;
    }
    let (mut info, mut streams) = (None, None);
    let mut timeline = Timeline::default();
    while !segment.is_empty() {
        match element(&mut segment, cancelled)? {
            (0x1549_a966, v) if info.is_none() => info = Some(clock(v, cancelled)?),
            (0x1654_ae6b, v) if streams.is_none() => streams = Some(tracks(v, cancelled)?),
            (0x1f43_b675, v) => {
                let (video, audio) = streams.as_ref()?;
                timeline.cluster(v, info.as_ref()?, video, *audio, cancelled)?;
            }
            (0x114d_9b74 | 0x1254_c367 | 0x1c53_bb6b | 0xec | 0xbf, _) => (),
            _ => return None,
        }
    }
    let (track, audio) = streams?;
    let clock = info?;
    // Half a segment tick can explain rounding between the two clocks, but
    // cannot extend the duration limit. Charge the later verified endpoint.
    let sound = &timeline.audio;
    let audio_tail = sound.frames >= 2
        && sound.last >= timeline.last_end
        && clock.end.saturating_sub(timeline.last_end) <= sound.last - sound.previous;
    let end = clock.end.max(timeline.last_end);
    if audio.is_some() != (sound.frames > 0)
        || (!audio_tail && clock.end.abs_diff(timeline.last_end) > clock.scale / 2)
        || timeline.last_end.checked_sub(timeline.first?)? < 2_000_000_000
        || end > 7_200_000_000_000
    {
        return None;
    }
    Some(Video {
        mime: "video/x-matroska",
        width: track.width,
        height: track.height,
        duration_ms: end.div_ceil(1_000_000),
        frames: timeline.frames,
    })
}
