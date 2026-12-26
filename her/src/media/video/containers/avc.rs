//! Shared AVC configuration and length-prefixed access units in ISO, FLV and Matroska.
use super::take;

// Read the RBSP directly from a NAL unit, skipping emulation prevention bytes.
// Only the short parameter-set prefix through the frame crop is needed.
pub(in crate::media::video) struct Bits<'a> {
    bytes: &'a [u8],
    zeros: u8,
    current: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    pub(in crate::media::video) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            zeros: 0,
            current: 0,
            left: 0,
        }
    }

    pub(in crate::media::video) fn read(&mut self, n: u32) -> Option<u32> {
        let mut result = 0;
        for _ in 0..n {
            if self.left == 0 {
                if self.zeros == 2 && self.bytes.first() == Some(&3) {
                    self.bytes = &self.bytes[1..];
                    self.zeros = 0;
                }
                self.current = take(&mut self.bytes, 1)?[0];
                self.zeros = if self.current == 0 {
                    self.zeros.saturating_add(1)
                } else {
                    0
                };
                self.left = 8;
            }
            self.left -= 1;
            result = (result << 1) | u32::from((self.current >> self.left) & 1);
        }
        Some(result)
    }

    pub(in crate::media::video) fn ue(&mut self) -> Option<u32> {
        let mut n = 0;
        while self.read(1)? == 0 {
            n += 1;
            if n > 31 {
                return None;
            }
        }
        Some((1 << n) - 1 + self.read(n)?)
    }
}

fn dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    let mut bits = Bits::new(sps.get(4..)?);
    bits.ue()?; // seq_parameter_set_id
    let chroma = match sps[1] {
        66 | 77 | 88 => 1,
        100 | 110 | 122 | 244 => {
            let id = bits.ue()?;
            if id > 3 || (id == 3 && bits.read(1)? != 0) {
                return None;
            }
            bits.ue()?;
            bits.ue()?;
            bits.read(1)?;
            if bits.read(1)? != 0 {
                return None;
            } // custom scaling matrices
            id
        }
        _ => return None,
    };
    bits.ue()?; // log2_max_frame_num_minus4
    match bits.ue()? {
        0 => {
            bits.ue()?;
        }
        2 => (),
        _ => return None,
    }
    bits.ue()?;
    bits.read(1)?;
    let mut w = bits.ue()?.checked_add(1)?.checked_mul(16)?;
    let rows = bits.ue()?.checked_add(1)?;
    let fields = 2 - bits.read(1)?;
    let mut h = rows.checked_mul(16 * fields)?;
    if fields == 2 {
        bits.read(1)?;
    }
    bits.read(1)?;
    if bits.read(1)? != 0 {
        let horizontal = if matches!(chroma, 1 | 2) { 2 } else { 1 };
        let vertical = if chroma == 1 { 2 } else { 1 };
        w = w.checked_sub(
            bits.ue()?
                .checked_add(bits.ue()?)?
                .checked_mul(horizontal)?,
        )?;
        h = h.checked_sub(
            bits.ue()?
                .checked_add(bits.ue()?)?
                .checked_mul(vertical * fields)?,
        )?;
    }
    Some((w, h))
}

fn parameter_set<'a>(config: &mut &'a [u8], kind: u8) -> Option<&'a [u8]> {
    let len = u16::from_be_bytes(take(config, 2)?.try_into().ok()?);
    let data = take(config, len.into())?;
    (data.len() > 1 && data[0] & 0x9f == kind).then_some(data)
}

pub(in crate::media::video) fn avc_config(
    mut config: &[u8],
    width: u32,
    height: u32,
) -> Option<usize> {
    let header = take(&mut config, 6)?;
    if header[0] != 1 || !matches!(header[4], 0xfc | 0xfd | 0xff) || header[5] != 0xe1 {
        return None;
    }
    let sps = parameter_set(&mut config, 7)?;
    if dimensions(sps)? != (width, height) || take(&mut config, 1)? != [1] {
        return None;
    }
    parameter_set(&mut config, 8)?;
    if !(config.is_empty() || header[1] >= 100 && config.len() == 4 && config[3] == 0) {
        return None;
    }
    Some(usize::from(header[4] & 3) + 1)
}

pub(in crate::media::video) fn avc_sample(
    mut bytes: &[u8],
    length_size: usize,
    cancelled: &dyn Fn() -> bool,
) -> Option<()> {
    let mut picture = false;
    while !bytes.is_empty() {
        if cancelled() {
            return None;
        }
        let len = take(&mut bytes, length_size)?
            .iter()
            .fold(0usize, |v, &b| (v << 8) | usize::from(b));
        let nal = take(&mut bytes, len)?;
        if nal.len() < 2 {
            return None;
        }
        match nal[0] & 0x9f {
            1 | 5 => {
                // first_mb_in_slice is an unsigned Exp-Golomb code. Its
                // leading bit is set only for the first slice of the picture.
                let first = nal[1] & 0x80 != 0;
                if first == picture {
                    return None;
                }
                picture = true;
            }
            6 | 9..=12 => (),
            _ => return None, // Includes midstream parameter set changes.
        }
    }
    picture.then_some(())
}
