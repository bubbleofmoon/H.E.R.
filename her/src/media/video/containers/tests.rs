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
