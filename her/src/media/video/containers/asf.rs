//! ASF with fixed-size data packets. Each payload fragment must continue the
//! same numbered, sized media object on its own stream until completion.
use super::{le16, le32, take, Timeline, Video};

const HEADER: u128 = 0x3026_b275_8e66_cf11_a6d9_00aa_0062_ce6c;
const FILE: u128 = 0xa1dc_ab8c_47a9_cf11_8ee4_00c0_0c20_5365;
const STREAM: u128 = 0x9107_dcb7_b7a9_cf11_8ee6_00c0_0c20_5365;
const EXTENSION: u128 = 0xb503_bf5f_2ea9_cf11_8ee3_00c0_0c20_5365;
const METADATA: u128 = 0xeacb_f8c5_af5b_7748_8467_aa8c_44fa_4cca;
const DESCRIPTION: u128 = 0x3326_b275_8e66_cf11_a6d9_00aa_0062_ce6c;
const EXT_DESCRIPTION: u128 = 0x40a4_d0d2_07e3_d211_97f0_00a0_c95e_a850;
const CODECS: u128 = 0x4052_d186_1d31_d011_a3a4_00a0_c903_48f6;
const VIDEO: u128 = 0xc0ef_19bc_4d5b_cf11_a8fd_0080_5f5c_442b;
const AUDIO: u128 = 0x409e_69f8_4d5b_cf11_a8fd_0080_5f5c_442b;
const DATA: u128 = 0x3626_b275_8e66_cf11_a6d9_00aa_0062_ce6c;
const INDEX: u128 = 0x9008_0033_b1e5_cf11_89f4_00a0_c903_49cb;

fn le64(bytes: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(i..)?.first_chunk()?))
}

fn guid(bytes: &[u8]) -> Option<u128> {
    Some(u128::from_be_bytes(*bytes.first_chunk()?))
}

fn object<'a>(bytes: &mut &'a [u8]) -> Option<(u128, &'a [u8])> {
    let header = take(bytes, 24)?;
    let len = usize::try_from(le64(header, 16)?.checked_sub(24)?).ok()?;
    Some((guid(header)?, take(bytes, len)?))
}

#[derive(Default)]
struct Stream {
    id: u8,
    sequence: Option<u8>,
    size: u32,
    received: u32,
    time: u64,
}

impl Stream {
    fn fragment(&mut self, header: &[u8], len: usize, time: u64) -> Option<bool> {
        let number = header[1];
        let offset = le32(header, 2)?;
        let size = le32(header, 7)?;
        if len == 0 || size == 0 || header[6] != 8 {
            return None;
        }
        if offset == 0 {
            if self.received != self.size
                || self.sequence.is_some_and(|n| n.wrapping_add(1) != number)
            {
                return None;
            }
            self.sequence = Some(number);
            self.received = 0;
            self.size = size;
            self.time = time;
        } else if self.sequence != Some(number)
            || self.time != time
            || self.size != size
            || self.received != offset
        {
            return None;
        }
        self.received = self.received.checked_add(u32::try_from(len).ok()?)?;
        (self.received <= self.size).then_some(self.received == self.size)
    }
}

#[derive(Default)]
struct Streams {
    width: u32,
    height: u32,
    video: Stream,
    audio: Stream,
    timeline: Timeline,
}

impl Streams {
    fn add(&mut self, bytes: &[u8]) -> Option<()> {
        let id = u8::try_from(le16(bytes, 48)?).ok()?;
        let size = le32(bytes, 40)? as usize;
        let mut rest = bytes.get(54..)?;
        let fmt = take(&mut rest, size)?;
        if !(1..=127).contains(&id)
            || id == self.video.id
            || id == self.audio.id
            || le64(bytes, 32)? != 0
            || rest.len() != le32(bytes, 44)? as usize
        {
            return None;
        }
        match guid(bytes)? {
            VIDEO if self.video.id == 0 => {
                self.width = le32(fmt, 0)?;
                self.height = le32(fmt, 4)?;
                let bitmap = fmt.get(11..)?;
                if bitmap.len() < 40
                    || bitmap.len() != usize::from(le16(fmt, 9)?)
                    || le32(bitmap, 0)? as usize != bitmap.len()
                    || le32(bitmap, 4)? != self.width
                    || le32(bitmap, 8)? != self.height
                    || le16(bitmap, 12)? != 1
                    || !matches!(&bitmap[16..20], b"WMV1" | b"WMV2" | b"WMV3" | b"WVC1")
                {
                    return None;
                }
                self.video.id = id;
            }
            AUDIO if self.audio.id == 0 && fmt.len() >= 16 => self.audio.id = id,
            _ => return None,
        }
        Some(())
    }

    fn packet(&mut self, bytes: &[u8], preroll: u64, end: u64) -> Option<()> {
        let mut rest = bytes.strip_prefix(&[0x82, 0, 0])?;
        let flags = take(&mut rest, 2)?;
        // Fixed packet length, byte object number, DWORD offset, byte
        // replicated-data length. Compressed payloads lack independent times.
        if flags[0] & !0x19 != 0 || flags[1] != 0x5d {
            return None;
        }
        let pad = match flags[0] >> 3 {
            0 => 0,
            1 => usize::from(take(&mut rest, 1)?[0]),
            2 => usize::from(le16(take(&mut rest, 2)?, 0)?),
            _ => return None,
        };
        rest = rest.get(..rest.len().checked_sub(pad)?)?;
        let clock = take(&mut rest, 6)?;
        let sent = u64::from(le32(clock, 0)?);
        if sent + u64::from(le16(clock, 4)?) > end {
            return None;
        }
        let multi = flags[0] & 1 != 0;
        let count = if multi {
            let field = take(&mut rest, 1)?[0];
            if field >> 6 != 2 {
                return None;
            }
            field & 63
        } else {
            1
        };
        for _ in 0..count {
            let h = take(&mut rest, 15)?;
            let id = h[0] & 127;
            let time = u64::from(le32(h, 11)?).checked_sub(preroll)?;
            if id == 0 || time >= end {
                return None;
            }
            let len = if multi {
                usize::from(le16(take(&mut rest, 2)?, 0)?)
            } else {
                rest.len()
            };
            take(&mut rest, len)?;
            if id == self.video.id {
                if self.video.sequence.is_none() && h[0] & 128 == 0 {
                    return None;
                }
                if self.video.fragment(h, len, time)? {
                    self.timeline.push(time);
                }
            } else if id == self.audio.id {
                self.audio.fragment(h, len, time)?;
            } else {
                return None;
            }
        }
        (count > 0 && rest.is_empty()).then_some(())
    }
}

pub(super) fn inspect(mut bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Video> {
    let file_size = bytes.len();
    let (HEADER, mut header) = object(&mut bytes)? else {
        return None;
    };
    let count = le32(take(&mut header, 6)?, 0)?;
    let mut file = None;
    let mut streams = Streams::default();
    for _ in 0..count {
        if cancelled() {
            return None;
        }
        match object(&mut header)? {
            (FILE, v) if file.is_none() => file = Some(v),
            (STREAM, v) => streams.add(v)?,
            (EXTENSION, v) => {
                let mut nested = v.get(22..)?;
                if nested.len() != le32(v, 18)? as usize {
                    return None;
                }
                while !nested.is_empty() {
                    if cancelled() || object(&mut nested)?.0 != METADATA {
                        return None;
                    }
                }
            }
            (CODECS | DESCRIPTION | EXT_DESCRIPTION, _) => (),
            _ => return None,
        }
    }
    let file = file?;
    let packet_size = le32(file, 68)?;
    if !header.is_empty()
        || file.len() != 80
        || le64(file, 16)? != file_size as u64
        || le32(file, 64)? & 1 != 0
        || packet_size == 0
        || packet_size != le32(file, 72)?
    {
        return None;
    }
    let preroll = le64(file, 56)?;
    let play = le64(file, 40)?.checked_sub(preroll.checked_mul(10_000)?)?;
    if !play.is_multiple_of(10_000) || le64(file, 48)? > play {
        return None;
    }
    let duration_ms = play / 10_000;
    let packets = le64(file, 32)?;
    let (DATA, data) = object(&mut bytes)? else {
        return None;
    };
    let payload = data.get(26..)?;
    if guid(data)? != guid(file)?
        || le64(data, 16)? != packets
        || packets.checked_mul(packet_size.into())? != payload.len() as u64
    {
        return None;
    }
    for packet in payload.chunks_exact(packet_size as usize) {
        if cancelled() {
            return None;
        }
        streams.packet(packet, preroll, duration_ms)?;
    }
    if !bytes.is_empty() {
        let (INDEX, index) = object(&mut bytes)? else {
            return None;
        };
        let entries = index.get(32..)?;
        if !bytes.is_empty()
            || guid(index)? != guid(file)?
            || entries.len() as u64 != u64::from(le32(index, 28)?) * 6
        {
            return None;
        }
        for entry in entries.as_chunks::<6>().0 {
            if cancelled() || u64::from(le32(entry, 0)?) + u64::from(le16(entry, 4)?) > packets {
                return None;
            }
        }
    }
    for stream in [&streams.video, &streams.audio] {
        if stream.id != 0 && (stream.sequence.is_none() || stream.received != stream.size) {
            return None;
        }
    }
    streams.timeline.verify(duration_ms)?;
    Some(Video {
        mime: "video/x-ms-wmv",
        width: streams.width,
        height: streams.height,
        duration_ms,
        frames: streams.timeline.frames,
    })
}
