//! In-memory inspection of one local video stream and optional audio.
//! Walk only bounded slices, with no per-sample allocations.
use super::Video;

mod asf;
mod avc;
mod avi;
mod flv;
mod mkv;
pub(super) use avc::{avc_config, avc_sample, Bits};

#[cfg(test)]
mod tests;

pub(super) fn inspect(bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Option<Video> {
    match bytes.get(..4)? {
        b"RIFF" => avi::inspect(bytes, cancelled),
        b"FLV\x01" => flv::inspect(bytes, cancelled),
        b"\x1a\x45\xdf\xa3" => mkv::inspect(bytes, cancelled),
        b"\x30\x26\xb2\x75" => asf::inspect(bytes, cancelled),
        _ => None,
    }
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (part, tail) = bytes.split_at_checked(n)?;
    *bytes = tail;
    Some(part)
}

fn le16(bytes: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(i..)?.first_chunk().copied()?))
}

fn le32(bytes: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(i..)?.first_chunk().copied()?))
}

fn be16(bytes: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.first_chunk()?))
}

// FLV and ASF timestamp frames in milliseconds, without a final sample
// duration. Confirm the reported endpoint against the last presentation gap.
// Keep presentation order independent of decode order for B-frames.
#[derive(Default)]
struct Timeline {
    first: Option<u64>,
    previous: u64,
    last: u64,
    frames: u64,
}

impl Timeline {
    fn push(&mut self, time: u64) {
        self.first = Some(self.first.map_or(time, |start| start.min(time)));
        if time >= self.last {
            self.previous = self.last;
            self.last = time;
        } else {
            self.previous = time.max(self.previous);
        }
        self.frames += 1;
    }

    fn verify(&self, end: u64) -> Option<()> {
        let interval = self.last - self.previous;
        (self.frames >= 2
            && interval != 0
            && self.last < end
            && (self.last + interval).abs_diff(end) <= 1
            && end - self.first? >= 2000
            && end <= 7_200_000)
            .then_some(())
    }
}
