mod containers;
mod iso;

pub(super) struct Video {
    pub(super) mime: &'static str,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) duration_ms: u64,
    pub(super) frames: u64,
}

// Padded Base64 must be strictly shorter than ten million bytes.
pub(super) const MAX_BYTES: usize = 7_499_997;

pub(super) fn signature(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(b"ftyp")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"AVI "))
        || bytes.starts_with(b"\x1a\x45\xdf\xa3")
        || bytes.starts_with(b"FLV")
        || bytes.starts_with(b"\x30\x26\xb2\x75")
}

pub(super) fn inspect(
    bytes: &[u8],
    max_pixels: u64,
    cancelled: &dyn Fn() -> bool,
) -> Option<Video> {
    if bytes.len() > MAX_BYTES || cancelled() || !signature(bytes) {
        return None;
    }
    let video = if bytes.get(4..8) == Some(b"ftyp") {
        iso::inspect(bytes, cancelled)?
    } else {
        containers::inspect(bytes, cancelled)?
    };
    let pixels = u64::from(video.width) * u64::from(video.height);
    (video.width.max(video.height) <= 16_384
        && (1..=max_pixels.min(64_000_000)).contains(&pixels)
        && video.frames > 0
        && (2_000..=7_200_000).contains(&video.duration_ms)
        && !cancelled())
    .then_some(video)
}
