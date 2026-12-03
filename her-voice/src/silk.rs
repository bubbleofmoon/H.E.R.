//! Safe Rust wrapper over the vendored Skype SILK v3 decoder (`SKP_Silk_SDK_Decode`).

use std::ffi::{c_int, c_void};
use std::fmt;

pub const SAMPLE_RATE_HZ: usize = 16_000;
pub const MAX_SECONDS: u64 = 60;
const MAX_FRAMES_PER_PACKET: c_int = 5;
const FRAME_BUFFER_SAMPLES: usize = 48 * 20; // MAX_API_FS_KHZ (48) * FRAME_LENGTH_MS (20)

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SilkError {
    MissingHeader,
    EmptyStream,
    MalformedFraming,
    InvalidMaxSeconds,
    DecoderInit(i32),
    DecodeFailed(i32),
}

impl fmt::Display for SilkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHeader => f.write_str("missing #!SILK_V3 header"),
            Self::EmptyStream => f.write_str("SILK stream contains no packets"),
            Self::MalformedFraming => f.write_str("malformed SILK packet framing"),
            Self::InvalidMaxSeconds => f.write_str("max_seconds must be in 1..=60"),
            Self::DecoderInit(code) => write!(f, "SILK decoder init failed ({code})"),
            Self::DecodeFailed(code) => write!(f, "SILK decode failed ({code})"),
        }
    }
}

impl std::error::Error for SilkError {}

#[repr(C)]
struct DecControl {
    api_sample_rate: i32,
    frame_size: c_int,
    frames_per_packet: c_int,
    more_internal_decoder_frames: c_int,
    in_band_fec_offset: c_int,
}

extern "C" {
    fn SKP_Silk_SDK_Get_Decoder_Size(dec_size_bytes: *mut i32) -> c_int;
    fn SKP_Silk_SDK_InitDecoder(dec_state: *mut c_void) -> c_int;
    fn SKP_Silk_SDK_Decode(
        dec_state: *mut c_void,
        dec_control: *mut DecControl,
        lost_flag: c_int,
        in_data: *const u8,
        n_bytes_in: c_int,
        samples_out: *mut i16,
        n_samples_out: *mut i16,
    ) -> c_int;
}

struct PacketIter<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for PacketIter<'a> {
    type Item = Result<&'a [u8], SilkError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        if self.rest.len() < 2 {
            self.rest = &[];
            return Some(Err(SilkError::MalformedFraming));
        }
        let len = i16::from_le_bytes([self.rest[0], self.rest[1]]);
        let after_len = &self.rest[2..];
        if len == -1 {
            self.rest = &[];
            return if after_len.is_empty() {
                None
            } else {
                Some(Err(SilkError::MalformedFraming))
            };
        }
        if len < 0 || after_len.len() < len as usize {
            self.rest = &[];
            return Some(Err(SilkError::MalformedFraming));
        }
        let (packet, tail) = after_len.split_at(len as usize);
        self.rest = tail;
        Some(Ok(packet))
    }
}

fn validate_stream(bytes: &[u8]) -> Result<&[u8], SilkError> {
    let body = bytes.strip_prefix(&[0x02]).unwrap_or(bytes);
    let payload = body
        .strip_prefix(b"#!SILK_V3")
        .ok_or(SilkError::MissingHeader)?;
    let mut packet_count = 0usize;
    for packet in (PacketIter { rest: payload }) {
        packet?;
        packet_count += 1;
    }
    if packet_count == 0 {
        return Err(SilkError::EmptyStream);
    }
    Ok(payload)
}

fn push_pcm_samples(out: &mut Vec<f32>, frame: &[i16], max_samples: usize) {
    let remaining = max_samples.saturating_sub(out.len());
    let take = frame.len().min(remaining);
    out.extend(
        frame[..take]
            .iter()
            .map(|&sample| f32::from(sample) / 32768.0),
    );
}

/// Decode a SILK v3 byte stream (with optional leading `0x02` and optional trailing `-1`) into
/// 16 kHz mono `f32` PCM samples normalized to `[-1.0, 1.0]`, capped at `max_seconds * 16_000`.
pub fn decode_silk_to_16k_f32(bytes: &[u8], max_seconds: u64) -> Result<Vec<f32>, SilkError> {
    if max_seconds == 0 || max_seconds > MAX_SECONDS {
        return Err(SilkError::InvalidMaxSeconds);
    }
    let payload = validate_stream(bytes)?;
    let max_samples = (max_seconds as usize).saturating_mul(SAMPLE_RATE_HZ);

    let mut dec_size: i32 = 0;
    // SAFETY: `dec_size` is a valid aligned stack `i32` pointer for `SKP_Silk_SDK_Get_Decoder_Size`.
    let rc = unsafe { SKP_Silk_SDK_Get_Decoder_Size(&mut dec_size) };
    if rc != 0 || dec_size <= 0 {
        return Err(SilkError::DecoderInit(rc));
    }

    // `Vec<u64>` guarantees >= 8-byte alignment for `SKP_Silk_decoder_state`.
    let mut dec_state = vec![0u64; (dec_size as usize).div_ceil(std::mem::size_of::<u64>())];
    let dec_ptr = dec_state.as_mut_ptr().cast::<c_void>();
    // SAFETY: `dec_ptr` points to zeroed 8-byte-aligned memory of at least `dec_size` bytes.
    let rc = unsafe { SKP_Silk_SDK_InitDecoder(dec_ptr) };
    if rc != 0 {
        return Err(SilkError::DecoderInit(rc));
    }

    let mut dec_control = DecControl {
        api_sample_rate: SAMPLE_RATE_HZ as i32,
        frame_size: 0,
        frames_per_packet: 1,
        more_internal_decoder_frames: 0,
        in_band_fec_offset: 0,
    };

    let mut out = Vec::new();
    let mut frame_buf = [0i16; FRAME_BUFFER_SAMPLES];

    for packet in (PacketIter { rest: payload }) {
        let packet = packet?;
        if out.len() >= max_samples {
            break;
        }
        if packet.is_empty() {
            let frames = dec_control
                .frames_per_packet
                .clamp(1, MAX_FRAMES_PER_PACKET);
            for _ in 0..frames {
                let mut n_samples_out: i16 = frame_buf.len() as i16;
                // SAFETY: `dec_ptr` is initialized, `lost_flag=1` ignores `in_data`/`n_bytes_in=0`,
                // and `frame_buf` holds `FRAME_BUFFER_SAMPLES` (> max 20 ms at 48 kHz) `i16` values.
                let rc = unsafe {
                    SKP_Silk_SDK_Decode(
                        dec_ptr,
                        &mut dec_control,
                        1,
                        std::ptr::null(),
                        0,
                        frame_buf.as_mut_ptr(),
                        &mut n_samples_out,
                    )
                };
                if rc != 0 {
                    return Err(SilkError::DecodeFailed(rc));
                }
                let count = (n_samples_out.max(0) as usize).min(frame_buf.len());
                push_pcm_samples(&mut out, &frame_buf[..count], max_samples);
                if out.len() >= max_samples {
                    break;
                }
            }
            continue;
        }

        const MAX_PACKET_BYTES: usize = 1020; // 1024 - 4; SKP_Silk_range_coder.c indexes &psRC->buffer[4]
        let mut pkt_buf = [0u8; 1024];
        if packet.len() > MAX_PACKET_BYTES {
            return Err(SilkError::DecodeFailed(-11));
        }
        pkt_buf[..packet.len()].copy_from_slice(packet);
        let pkt_len = packet.len() as c_int;
        let mut frames = 0;
        loop {
            let mut n_samples_out: i16 = frame_buf.len() as i16;
            // SAFETY: `dec_ptr` is initialized, `pkt_buf` has 1024 bytes zero-padded at the tail for
            // short packets (`SKP_Silk_range_dec_init` reads `buffer[0..4]` and `SKP_Silk_range_coder.c`
            // indexes `&psRC->buffer[4]`), `4 + packet.len() <= 1024` (`pkt_len <= 1020`), and
            // `frame_buf` holds `FRAME_BUFFER_SAMPLES` `i16` values.
            let rc = unsafe {
                SKP_Silk_SDK_Decode(
                    dec_ptr,
                    &mut dec_control,
                    0,
                    pkt_buf.as_ptr(),
                    pkt_len,
                    frame_buf.as_mut_ptr(),
                    &mut n_samples_out,
                )
            };
            if rc != 0 {
                return Err(SilkError::DecodeFailed(rc));
            }
            let count = (n_samples_out.max(0) as usize).min(frame_buf.len());
            push_pcm_samples(&mut out, &frame_buf[..count], max_samples);
            frames += 1;
            if dec_control.more_internal_decoder_frames == 0
                || frames >= MAX_FRAMES_PER_PACKET
                || out.len() >= max_samples
            {
                break;
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
pub(crate) fn encode_pcm_for_test(
    samples: &[i16],
    sample_rate_hz: i32,
    qq_prefix: bool,
    end_marker: bool,
) -> Vec<u8> {
    #[repr(C)]
    #[derive(Default)]
    struct EncControl {
        api_sample_rate: i32,
        max_internal_sample_rate: i32,
        packet_size: c_int,
        bit_rate: i32,
        packet_loss_percentage: c_int,
        complexity: c_int,
        use_in_band_fec: c_int,
        use_dtx: c_int,
    }

    extern "C" {
        fn SKP_Silk_SDK_Get_Encoder_Size(enc_size_bytes: *mut i32) -> c_int;
        fn SKP_Silk_SDK_InitEncoder(enc_state: *mut c_void, enc_status: *mut EncControl) -> c_int;
        fn SKP_Silk_SDK_Encode(
            enc_state: *mut c_void,
            enc_control: *const EncControl,
            samples_in: *const i16,
            n_samples_in: c_int,
            out_data: *mut u8,
            n_bytes_out: *mut i16,
        ) -> c_int;
    }

    let mut size: i32 = 0;
    // SAFETY: `size` points to a valid mutable i32 on the stack.
    let rc = unsafe { SKP_Silk_SDK_Get_Encoder_Size(&mut size) };
    assert_eq!(rc, 0);
    let mut state = vec![0u64; (size as usize).div_ceil(std::mem::size_of::<u64>())];
    let mut status = EncControl::default();
    // SAFETY: `state` has `size` bytes allocated per `SKP_Silk_SDK_Get_Encoder_Size`.
    let rc = unsafe { SKP_Silk_SDK_InitEncoder(state.as_mut_ptr().cast::<c_void>(), &mut status) };
    assert_eq!(rc, 0);

    let frame_samples = (sample_rate_hz / 50) as usize;
    let control = EncControl {
        api_sample_rate: sample_rate_hz,
        max_internal_sample_rate: sample_rate_hz.min(24_000),
        packet_size: frame_samples as c_int,
        bit_rate: 24_000,
        packet_loss_percentage: 0,
        complexity: 1,
        use_in_band_fec: 0,
        use_dtx: 0,
    };

    let mut out = Vec::new();
    if qq_prefix {
        out.push(0x02);
    }
    out.extend_from_slice(b"#!SILK_V3");

    for chunk in samples.chunks(frame_samples) {
        let mut padded;
        let frame = if chunk.len() == frame_samples {
            chunk
        } else {
            padded = vec![0i16; frame_samples];
            padded[..chunk.len()].copy_from_slice(chunk);
            &padded
        };
        let mut packet_buf = [0u8; 1024];
        let mut n_bytes_out: i16 = packet_buf.len() as i16;
        // SAFETY: encoder state, control, input frame, and output buffer are valid for the call.
        let rc = unsafe {
            SKP_Silk_SDK_Encode(
                state.as_mut_ptr().cast::<c_void>(),
                &control,
                frame.as_ptr(),
                frame.len() as c_int,
                packet_buf.as_mut_ptr(),
                &mut n_bytes_out,
            )
        };
        assert_eq!(rc, 0);
        out.extend_from_slice(&n_bytes_out.to_le_bytes());
        out.extend_from_slice(&packet_buf[..n_bytes_out as usize]);
    }
    if end_marker {
        out.extend_from_slice(&(-1i16).to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_pcm(sample_rate_hz: usize, duration_ms: usize, freq_hz: f32) -> Vec<i16> {
        let count = sample_rate_hz * duration_ms / 1000;
        (0..count)
            .map(|i| {
                let t = i as f32 / sample_rate_hz as f32;
                ((2.0 * std::f32::consts::PI * freq_hz * t).sin() * 12_000.0) as i16
            })
            .collect()
    }

    #[test]
    fn decodes_16k_and_24k_qq_silk_with_dtx_and_terminator_to_16k_f32() {
        let pcm16 = sine_pcm(16_000, 300, 440.0);
        let silk16 = encode_pcm_for_test(&pcm16, 16_000, true, true);
        let decoded16 = decode_silk_to_16k_f32(&silk16, 60).expect("decode 16k silk");
        assert_eq!(decoded16.len(), 16_000 * 300 / 1000);
        assert!(decoded16
            .iter()
            .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        let peak16 = decoded16
            .iter()
            .copied()
            .map(f32::abs)
            .fold(0.0f32, f32::max);
        assert!(peak16 > 0.1, "expected audible sine wave, peak={peak16}");

        // 24 kHz QQ SILK stream without 0x02 or -1 terminator still decodes directly to 16 kHz.
        let pcm24 = sine_pcm(24_000, 200, 520.0);
        let silk24 = encode_pcm_for_test(&pcm24, 24_000, false, false);
        let decoded24 = decode_silk_to_16k_f32(&silk24, 60).expect("decode 24k silk");
        assert_eq!(decoded24.len(), 16_000 * 200 / 1000);
        assert!(decoded24
            .iter()
            .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));

        // Explicit zero-length DTX packet after an active packet.
        let mut with_dtx = encode_pcm_for_test(&pcm16[..320], 16_000, true, false);
        with_dtx.extend_from_slice(&0i16.to_le_bytes());
        with_dtx.extend_from_slice(&(-1i16).to_le_bytes());
        let decoded_dtx = decode_silk_to_16k_f32(&with_dtx, 60).expect("decode silk with DTX");
        assert_eq!(decoded_dtx.len(), 640);
    }

    #[test]
    fn caps_decoded_output_at_max_seconds() {
        let pcm = sine_pcm(16_000, 2_000, 440.0);
        let silk = encode_pcm_for_test(&pcm, 16_000, true, true);
        let decoded = decode_silk_to_16k_f32(&silk, 1).expect("decode capped to 1s");
        assert_eq!(decoded.len(), SAMPLE_RATE_HZ);
    }

    #[test]
    fn rejects_malformed_silk_streams() {
        assert_eq!(
            decode_silk_to_16k_f32(b"not silk", 60),
            Err(SilkError::MissingHeader)
        );
        assert_eq!(
            decode_silk_to_16k_f32(b"\x02#!SILK_V3", 60),
            Err(SilkError::EmptyStream)
        );
        assert_eq!(
            decode_silk_to_16k_f32(b"#!SILK_V3\xff\xff", 60),
            Err(SilkError::EmptyStream)
        );
        // Truncated packet length
        assert_eq!(
            decode_silk_to_16k_f32(b"#!SILK_V3\x05", 60),
            Err(SilkError::MalformedFraming)
        );
        // Negative length other than -1
        assert_eq!(
            decode_silk_to_16k_f32(b"#!SILK_V3\xfe\xff", 60),
            Err(SilkError::MalformedFraming)
        );
        // Trailing bytes after -1 terminator
        assert_eq!(
            decode_silk_to_16k_f32(b"#!SILK_V3\x00\x00\xff\xff\x00", 60),
            Err(SilkError::MalformedFraming)
        );
        // Oversized packet payload (> MAX_ARITHM_BYTES = 1024)
        let mut too_big_pkt = b"#!SILK_V3".to_vec();
        too_big_pkt.extend_from_slice(&1025i16.to_le_bytes());
        too_big_pkt.extend(std::iter::repeat_n(0xAAu8, 1025));
        assert!(matches!(
            decode_silk_to_16k_f32(&too_big_pkt, 60),
            Err(SilkError::DecodeFailed(_))
        ));
        // Invalid max_seconds
        assert_eq!(
            decode_silk_to_16k_f32(b"#!SILK_V3\x00\x00", 0),
            Err(SilkError::InvalidMaxSeconds)
        );
        assert_eq!(
            decode_silk_to_16k_f32(b"#!SILK_V3\x00\x00", 61),
            Err(SilkError::InvalidMaxSeconds)
        );
    }

    #[test]
    fn rejects_packet_exceeding_max_packet_bytes() {
        let mut pkt = b"#!SILK_V3".to_vec();
        pkt.extend_from_slice(&1021i16.to_le_bytes());
        pkt.extend(std::iter::repeat_n(0xAAu8, 1021));
        assert_eq!(
            decode_silk_to_16k_f32(&pkt, 60),
            Err(SilkError::DecodeFailed(-11))
        );
    }
}
