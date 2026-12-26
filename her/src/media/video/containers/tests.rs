use crate::media::video::inspect;
use base64::{engine::general_purpose::STANDARD, Engine};

const PIXELS: u64 = 64 * 48;

// These offsets address fields in the independently played fixtures. Every
// negative case changes one field in an otherwise accepted original.
fn original(encoded: &str, mime: &str) -> Vec<u8> {
    let bytes = STANDARD.decode(encoded.trim()).unwrap();
    let video = inspect(&bytes, PIXELS, &|| false).expect(mime);
    assert_eq!(video.mime, mime);
    assert_eq!(
        (video.width, video.height, video.duration_ms),
        (64, 48, 3000)
    );
    assert!(inspect(&bytes, PIXELS - 1, &|| false).is_none());
    assert!(inspect(&bytes, PIXELS, &|| true).is_none());
    assert!(inspect(&bytes[..bytes.len() - 1], PIXELS, &|| false).is_none());
    bytes
}

fn reject(bytes: &[u8], at: usize, change: &[u8]) {
    let mut bad = bytes.to_vec();
    bad[at..at + change.len()].copy_from_slice(change);
    assert!(inspect(&bad, PIXELS, &|| false).is_none(), "field at {at}");
}

#[test]
fn avi_requires_matching_frame_data_clock_and_index() {
    let avi = original(
        include_str!("../../../../tests/fixtures/visual/sample.avi.b64"),
        "video/x-msvideo",
    );
    reject(&avi, 48, &[11]); // avih total frames
    reject(&avi, 132, &[5]); // strh sample rate
    reject(&avi, 176, &[32]); // bitmap width
    reject(&avi, 6365, &[0]); // first JPEG end marker
    reject(&avi, 13332, &[5]); // first idx1 offset
}

#[test]
fn matroska_requires_a_local_track_with_proven_end_time() {
    let mkv = original(
        include_str!("../../../../tests/fixtures/visual/sample.mkv.b64"),
        "video/x-matroska",
    );
    reject(&mkv, 231, &[0x3c, 0xb9, 0x23]); // linked previous segment
    reject(&mkv, 265, &f64::NAN.to_be_bytes());
    reject(&mkv, 353, &[32]); // pixel width disagrees with H.264
    reject(&mkv, 1680, &3000_u16.to_be_bytes()); // final block exceeds segment
    reject(&mkv, 1686, &[100]); // NAL exceeds block
}

#[test]
fn matroska_rejects_rgb_in_vp9_profile_zero() {
    let mkv = original(
        include_str!("../../../../tests/fixtures/visual/vp9.mkv.b64"),
        "video/x-matroska",
    );
    reject(&mkv, 659, &[mkv[659] | 0xe0]); // keyframe color space
}

fn audio_end() -> Vec<u8> {
    STANDARD
        .decode(include_str!("../../../../tests/fixtures/visual/audio-end.mkv.b64").trim())
        .unwrap()
}

#[test]
fn matroska_allows_continuous_audio_beyond_the_video() {
    // Twelve video frames over 3 s, then AAC continues in 64 ms packets.
    let mkv = audio_end();
    let video = inspect(&mkv, PIXELS, &|| false).expect("continuous audio tail");
    assert_eq!((video.duration_ms, video.frames), (3514, 12));
    reject(&mkv, 6306, &[0xec]); // missing packet at 3200 ms
    reject(&mkv, 265, &3522_f64.to_be_bytes()); // past the last packet
}

#[test]
fn matroska_counts_the_first_packet_of_a_continuous_audio_run() {
    let mut mkv = audio_end();
    // Void the packets at 2816 and 2880 ms. The run starting at 2944 ms
    // spans the 3000 ms video end only if its first packet counts.
    mkv[5785] = 0xec;
    mkv[5871] = 0xec;
    let video = inspect(&mkv, PIXELS, &|| false).expect("audio spans video end");
    assert_eq!((video.duration_ms, video.frames), (3514, 12));
    reject(&mkv, 5962, &[0xec]); // starting at 3008 ms leaves a gap
}

#[test]
fn matroska_requires_the_first_audio_interval_to_match_its_duration() {
    let mut mkv = audio_end();
    // Void two packets and use five freed bytes to wrap the 2944 ms
    // packet in a BlockGroup with an explicit 64 ms BlockDuration.
    mkv[5785..5788].copy_from_slice(&[0xec, 0x40, 0xa9]);
    mkv[5957..5963].copy_from_slice(&[0xa0, 0xd7, 0x9b, 0x81, 64, 0xa1]);
    mkv[5967] = 0; // Block has no SimpleBlock keyframe flag
    assert!(inspect(&mkv, PIXELS, &|| false).is_some());
    reject(&mkv, 5961, &[32]); // ends at 2976 ms, next packet at 3008 ms
}

#[test]
fn matroska_rejects_a_sparse_audio_tail() {
    // Replace the packets at 2816 through 3392 ms with a single Void.
    // The last packet at 3456 ms cannot explain the resulting 704 ms gap.
    reject(&audio_end(), 5785, &[0xec, 0x43, 0x6e]);
}

#[test]
fn flash_video_needs_frames_matching_the_declared_metadata() {
    let flv = original(
        include_str!("../../../../tests/fixtures/visual/sample.flv.b64"),
        "video/x-flv",
    );
    reject(&flv, 53, &4_f64.to_be_bytes()); // duration
    reject(&flv, 69, &32_f64.to_be_bytes()); // width
    reject(&flv, 222, &[0x17]); // AVC without configuration
    reject(&flv, 2256, &[1]); // high timestamp byte
    reject(&flv, 2273, &[0]); // final previous-tag-size
}

#[test]
fn windows_media_requires_whole_timed_video_objects() {
    let wmv = original(
        include_str!("../../../../tests/fixtures/visual/sample.wmv.b64"),
        "video/x-ms-wmv",
    );
    reject(&wmv, 94, &71_000_000_u64.to_le_bytes()); // play duration
    reject(&wmv, 118, &[3]); // broadcast
    reject(&wmv, 506, &[32]); // encoded width
    reject(&wmv, 698, &[90]); // first media object size
    reject(&wmv, 2811, &6500_u32.to_le_bytes()); // last presentation timestamp
}
