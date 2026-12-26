use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

pub(super) fn pictures(rig: &mut Rig, originals: Vec<Vec<u8>>) -> Vec<Value> {
    let mut segments = vec![text_seg("study movement")];
    for (id, source) in originals.iter().enumerate() {
        segments.push(json!({"type":"image","data":{
            "file":format!("{id}.jpg"),"file_size":source.len()
        }}));
    }
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
        if action != "get_image" {
            return None;
        }
        let id = body["file"]
            .as_str()?
            .strip_suffix(".jpg")?
            .parse::<usize>()
            .ok()?;
        Some(json!({"status":"ok","retcode":0,"data":{"base64":STANDARD.encode(&originals[id])}}))
    }));
    segments
}

fn motion_rig(model: &str) -> Rig {
    Rig::new(
        "motion",
        Seed {
            config: json!({"harness":{"model":model}}),
            ..Default::default()
        },
    )
}

pub(super) fn videos(body: &Value) -> Vec<Vec<u8>> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "video_url")
        .map(|part| {
            assert_eq!(part["fps"], 2);
            STANDARD
                .decode(
                    part["video_url"]["url"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("data:video/x-msvideo;base64,")
                        .unwrap(),
                )
                .unwrap()
        })
        .collect()
}

#[test]
fn automatic_visual_input_preserves_motion_in_short_gif() {
    let mut rig = motion_rig("qwen3.8-flash");
    let segments = pictures(&mut rig, vec![media_fixtures::gif(3, 32, 32)]);
    rig.start();
    rig.push(group_event(19601, 1001, "tester", "", segments));
    assert!(rig.wait_prompts(1)[0].images.is_empty());
    let clips = videos(&lock(&rig.model.requests)[0]);
    assert_eq!(clips.len(), 1, "expected a complete animated GIF as video");
    media_fixtures::evidence("short-gif.avi", &clips[0]);
    // 14 cycles of three 50 ms images stop at the first complete 2.1 s boundary.
    assert_eq!(&clips[0][..4], b"RIFF");
    assert_eq!(&clips[0][8..12], b"AVI ");
    assert_eq!(&clips[0][32..36], &50_000u32.to_le_bytes());
    assert_eq!(&clips[0][48..52], &42u32.to_le_bytes());
}

// Walk the captured AVI in playback order, cross-checking the index against
// physical chunk boundaries. Each sample reports its duration and two RGB probes.
fn read_avi(bytes: &[u8], expected: (u32, u32)) -> Vec<(u32, [u8; 3], [u8; 3])> {
    fn word(data: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
    }

    fn chunk<'a>(input: &mut &'a [u8], id: &[u8; 4]) -> &'a [u8] {
        let data = *input;
        assert_eq!(&data[..4], id);
        let size = word(data, 4) as usize;
        *input = &data[8 + size.next_multiple_of(2)..];
        &data[8..8 + size]
    }

    fn list<'a>(input: &mut &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        chunk(input, b"LIST").strip_prefix(kind).unwrap()
    }

    let mut file = bytes;
    let mut avi = chunk(&mut file, b"RIFF").strip_prefix(b"AVI ").unwrap();
    assert!(file.is_empty());
    let mut headers = list(&mut avi, b"hdrl");
    let main = chunk(&mut headers, b"avih");
    let mut stream = list(&mut headers, b"strl");
    let video = chunk(&mut stream, b"strh");
    let bitmap = chunk(&mut stream, b"strf");
    assert!(headers.is_empty() && stream.is_empty());
    assert_eq!((main.len(), video.len(), bitmap.len()), (56, 56, 40));
    assert_ne!(word(main, 12) & 0x10, 0); // AVIF_HASINDEX
    assert_eq!(word(main, 24), 1);
    assert_eq!((word(main, 32), word(main, 36)), expected);
    assert_eq!(&video[..8], b"vidsMJPG");
    assert_eq!(word(video, 28), 0);
    assert_eq!(word(bitmap, 0), 40);
    assert_eq!((word(bitmap, 4), word(bitmap, 8)), expected);
    assert_eq!(&bitmap[12..16], &[1, 0, 24, 0]);
    assert_eq!(&bitmap[16..20], b"MJPG");

    let millis = word(main, 0) / 1000;
    assert!(millis >= 10);
    assert_eq!(word(main, 0), millis * 1000);
    let rate = u64::from(word(video, 24));
    assert!(rate > 0);
    assert_eq!(rate * u64::from(millis), 1000 * u64::from(word(video, 20)));
    let count = word(main, 16);
    assert_eq!(word(video, 32), count);
    assert!((2_000..=7_200_000).contains(&(u64::from(count) * u64::from(millis))));

    let mut movie = list(&mut avi, b"movi");
    let index = chunk(&mut avi, b"idx1");
    assert!(avi.is_empty());
    assert_eq!(index.len(), count as usize * 16);
    let movie_size = movie.len() + 4; // offsets start at the movi FourCC
    let mut frames = Vec::new();
    for entry in index.as_chunks::<16>().0 {
        assert_eq!(&entry[..4], b"00dc");
        assert_eq!(word(entry, 4), 0x10); // AVIIF_KEYFRAME
        assert_eq!(word(entry, 8) as usize, movie_size - movie.len());
        let jpeg = chunk(&mut movie, b"00dc");
        assert_eq!(word(entry, 12) as usize, jpeg.len());
        assert!(jpeg.ends_with(&[0xff, 0xd9]));
        let rgb = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        assert_eq!(rgb.dimensions(), expected);
        let (w, h) = expected;
        frames.push((
            millis,
            rgb.get_pixel(w / 4, h / 2).0,
            rgb.get_pixel(3 * w / 4, h / 2).0,
        ));
    }
    assert!(movie.is_empty());
    frames
}

use image::{ImageFormat, Rgba, RgbaImage};

const RED: [u8; 3] = [240, 0, 0];
const GREEN: [u8; 3] = [0, 240, 0];
const BLUE: [u8; 3] = [0, 0, 240];
const WHITE: [u8; 3] = [255; 3];

fn solid(width: u32, [r, g, b]: [u8; 3], alpha: u8) -> RgbaImage {
    RgbaImage::from_pixel(width, 24, Rgba([r, g, b, alpha]))
}

pub(super) fn gif(single: bool) -> Vec<u8> {
    let mut data = vec![];
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut data);
        let mut blue = solid(32, BLUE, 255);
        let mut green = solid(32, GREEN, 255);
        for y in 0..24 {
            for x in 0..16 {
                blue.put_pixel(16 + x, y, Rgba([0; 4]));
                green.put_pixel(x, y, Rgba([0; 4]));
            }
        }
        let frames = if single {
            vec![blue]
        } else {
            vec![solid(32, RED, 255), blue, green, solid(32, RED, 0)]
        };
        for frame in frames {
            encoder
                .encode_frame(image::Frame::from_parts(
                    frame,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(500, 1),
                ))
                .unwrap();
        }
    }
    let offsets: Vec<_> = data
        .windows(3)
        .enumerate()
        .filter_map(|(i, b)| (b == [0x21, 0xf9, 4]).then_some(i + 3))
        .collect();
    assert_eq!(offsets.len(), if single { 1 } else { 4 });
    for (i, dispose) in offsets.into_iter().zip([1, 3, 2, 1]) {
        data[i] = (data[i] & !0x1c) | (dispose << 2);
    }
    data
}

fn encoded(image: RgbaImage, format: ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, format).unwrap();
    out.into_inner()
}

pub(super) fn webp() -> Vec<u8> {
    webp_frames(
        32,
        24,
        [
            (0, 32, RED, 255, 0, 2),
            (0, 16, BLUE, 255, 130, 3),
            (16, 16, GREEN, 255, 260, 2),
            (0, 32, BLUE, 128, 800, 0),
        ],
    )
}

fn webp_frames(
    canvas: u32,
    height: u32,
    frames: impl IntoIterator<Item = (u32, u32, [u8; 3], u8, u32, u8)>,
) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
        out.extend(tag);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if !data.len().is_multiple_of(2) {
            out.push(0)
        }
    }
    let mut data = b"RIFF    WEBP".to_vec();
    let mut header = vec![18, 0, 0, 0];
    header.extend(&(canvas - 1).to_le_bytes()[..3]);
    header.extend(&(height - 1).to_le_bytes()[..3]);
    chunk(&mut data, b"VP8X", &header);
    chunk(&mut data, b"ANIM", &[0; 6]);
    for (x, width, [r, g, b], alpha, delay, flags) in frames {
        let pixels = RgbaImage::from_pixel(width, height, Rgba([r, g, b, alpha]));
        let image = encoded(pixels, ImageFormat::WebP);
        let mut frame = vec![];
        for field in [x / 2, 0, width - 1, height - 1, delay] {
            frame.extend(&field.to_le_bytes()[..3]);
        }
        frame.push(flags);
        frame.extend(&image[12..]);
        chunk(&mut data, b"ANMF", &frame);
    }
    let len = data.len() as u32 - 8;
    data[4..8].copy_from_slice(&len.to_le_bytes());
    data
}

fn png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(tag);
    out.extend(data);
    let mut crc = u32::MAX;
    for byte in tag.iter().chain(data) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 * (crc & 1));
        }
    }
    out.extend((!crc).to_be_bytes());
}

fn apng() -> Vec<u8> {
    let poster = encoded(solid(32, WHITE, 255), ImageFormat::Png);
    let mut out = poster[..33].to_vec();
    png_chunk(&mut out, b"acTL", &[0, 0, 0, 4, 0, 0, 0, 0]);
    out.extend(&poster[33..poster.len() - 12]);
    for (index, (width, color, alpha, dispose, blend)) in [
        (32, RED, 255, 0, 0),
        (16, BLUE, 255, 1, 0),
        (16, GREEN, 255, 2, 0),
        (32, BLUE, 128, 0, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let seq = index as u32 * 2;
        let mut control = seq.to_be_bytes().to_vec();
        for n in [width, 24u32, 0, 0] {
            control.extend(n.to_be_bytes())
        }
        control.extend([0, 1, 0, 3, dispose, blend]);
        png_chunk(&mut out, b"fcTL", &control);
        let png = encoded(solid(width, color, alpha), ImageFormat::Png);
        let mut raw = (seq + 1).to_be_bytes().to_vec();
        assert_eq!(&png[37..41], b"IDAT");
        raw.extend(&png[41..png.len() - 16]);
        png_chunk(&mut out, b"fdAT", &raw);
    }
    png_chunk(&mut out, b"IEND", &[]);
    out
}

// The default image participates in playback.
fn full_apng(width: u32, height: u32, count: u8) -> Vec<u8> {
    let frame = |pixel| {
        encoded(
            RgbaImage::from_pixel(width, height, Rgba(pixel)),
            ImageFormat::Png,
        )
    };
    let first = frame([240, 0, 0, 128]);
    let mut out = first[..33].to_vec();
    png_chunk(&mut out, b"acTL", &[0, 0, 0, count, 0, 0, 0, 0]);
    let mut control = 0u32.to_be_bytes().to_vec();
    control.extend(&first[16..24]);
    control.extend([0; 8]);
    control.extend([0, 1, 0, 1, 0, 0]); // one second, replace canvas
    png_chunk(&mut out, b"fcTL", &control);
    if count == 1 {
        out.extend(&first[33..]);
        return out;
    }
    out.extend(&first[33..first.len() - 12]);
    let second = frame([0, 240, 0, 128]);
    control[3] = 1;
    png_chunk(&mut out, b"fcTL", &control);
    let mut chunks = &second[33..second.len() - 12];
    let mut raw = 2u32.to_be_bytes().to_vec();
    while !chunks.is_empty() {
        let size = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        assert_eq!(&chunks[4..8], b"IDAT");
        raw.extend(&chunks[8..8 + size]);
        chunks = &chunks[12 + size..];
    }
    png_chunk(&mut out, b"fdAT", &raw);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

fn playback(data: &[u8], size: (u32, u32), expected: &[(u32, [u8; 3], [u8; 3])]) {
    let mut samples = read_avi(data, size).into_iter();
    for &(duration, left, right) in expected {
        let mut elapsed = 0;
        while elapsed < duration {
            let (ms, l, r) = samples.next().unwrap();
            for (actual, expected) in [(l, left), (r, right)] {
                assert!(
                    actual
                        .into_iter()
                        .zip(expected)
                        .all(|(a, b)| a.abs_diff(b) <= 5),
                    "{actual:?} vs {expected:?}"
                );
            }
            elapsed += ms;
        }
        assert_eq!(elapsed, duration);
    }
    assert!(samples.next().is_none());
}

#[test]
fn automatic_visual_input_admin_plays_large_rgba_layers() {
    let mut rig = Rig::new(
        "admin-motion",
        Seed {
            mode: "closed-agent",
            config: json!({"harness":{"model":"qwen4-max"}}),
            ..Default::default()
        },
    );
    let webp = webp_frames(
        800,
        800,
        [(0, 800, BLUE, 128, 1000, 2), (0, 800, RED, 128, 1000, 2)],
    );
    let segments = pictures(&mut rig, vec![webp, full_apng(800, 800, 2)]);
    rig.start();
    rig.push(private_event(19608, OWNER, "owner", segments));
    let prompt = rig.wait_prompts(1).remove(0);
    let clips = videos(&lock(&rig.model.requests)[0]);
    assert_eq!(
        clips.len(),
        2,
        "Admin agent expected full WebP and APNG playback"
    );
    assert!(prompt.images.is_empty() && !prompt.text.contains("不可用"));
    // Half-transparent channels over the white video matte.
    let red = [247, 127, 127];
    let green = [127, 247, 127];
    let blue = [127, 127, 247];
    media_fixtures::evidence("admin-webp.avi", &clips[0]);
    media_fixtures::evidence("admin-apng.avi", &clips[1]);
    playback(
        &clips[0],
        (800, 800),
        &[(1000, blue, blue), (1000, red, red)],
    );
    playback(
        &clips[1],
        (800, 800),
        &[(1000, red, red), (1000, green, green)],
    );
}

#[test]
fn automatic_visual_input_allows_first_frame_control_before_animation_control() {
    let mut rig = motion_rig("qwen3.8-flash");
    let mut valid = full_apng(32, 24, 2);
    // After IHDR, move the 20-byte acTL past the 38-byte fcTL. Both precede IDAT.
    valid[33..91].rotate_left(20);
    let mut missing = valid.clone();
    missing.drain(71..91);
    let mut duplicate = valid.clone();
    duplicate.splice(71..71, valid[71..91].iter().copied());
    let mut duplicate_frame = valid.clone();
    duplicate_frame.splice(71..71, valid[33..71].iter().copied());
    let mut bad_sequence = valid.clone();
    let mut control = valid[41..67].to_vec();
    control[3] = 1;
    let mut wrong = vec![];
    png_chunk(&mut wrong, b"fcTL", &control);
    bad_sequence.splice(33..71, wrong);
    let segments = pictures(
        &mut rig,
        vec![valid, missing, duplicate, duplicate_frame, bad_sequence],
    );
    rig.start();
    rig.push(group_event(19609, 1001, "tester", "", segments));
    let prompt = rig.wait_prompts(1).remove(0);
    let clips = videos(&lock(&rig.model.requests)[0]);
    assert_eq!(clips.len(), 1, "only the reordered APNG should play");
    assert!(prompt.images.is_empty() && prompt.text.contains("不可用"));
    media_fixtures::evidence("early-fctl.avi", &clips[0]);
    let red = [247, 127, 127];
    let green = [127, 247, 127];
    playback(
        &clips[0],
        (32, 24),
        &[(1000, red, red), (1000, green, green)],
    );
}

#[test]
fn automatic_visual_input_single_frame_png_uses_only_still_workspace() {
    let mut rig = motion_rig("qwen4-max");
    // This canvas fits the still workspace. A second, taller canvas exceeds
    // the decode limit even without allocating any video output.
    let segments = pictures(
        &mut rig,
        vec![full_apng(2560, 2500, 1), full_apng(2560, 2700, 1)],
    );
    rig.start();
    rig.push(group_event(19610, 1001, "tester", "", segments));
    let prompt = rig.wait_prompts(1).remove(0);
    assert_eq!(prompt.images.len(), 1, "expected one lossless still");
    assert!(prompt.text.contains("不可用"));
    assert!(videos(&lock(&rig.model.requests)[0]).is_empty());
    let still = STANDARD
        .decode(
            prompt.images[0]
                .strip_prefix("data:image/png;base64,")
                .unwrap(),
        )
        .unwrap();
    media_fixtures::evidence("single-apng.png", &still);
    let pixels = image::load_from_memory(&still).unwrap().into_rgba8();
    assert_eq!(pixels.dimensions(), (2560, 2500));
    assert_eq!(pixels.get_pixel(1280, 1250).0, [240, 0, 0, 128]);
}

#[test]
fn non_target_chat_samples_webp_as_stills() {
    let mut rig = motion_rig("ticket12-model");
    let segments = pictures(&mut rig, vec![media_fixtures::webp_animation(9)]);
    rig.start();
    rig.push(group_event(19611, 1001, "tester", "", segments));
    let prompt = rig.wait_prompts(1).remove(0);
    let requests = lock(&rig.model.requests);
    assert_eq!(requests[0]["model"], "ticket12-model");
    assert!(videos(&requests[0]).is_empty());
    assert!(prompt.text.contains("动图，共 9 帧，已均匀抽取 8 帧"));
    assert_eq!(prompt.images.len(), 8);
    // Blue channel of the fixture at source frames 0 through 6 and 8.
    for (uri, blue) in prompt.images.iter().zip([0, 13, 26, 39, 52, 65, 78, 104]) {
        let jpeg = STANDARD
            .decode(uri.strip_prefix("data:image/jpeg;base64,").unwrap())
            .unwrap();
        let rgb = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert!(rgb.get_pixel(0, 0)[2].abs_diff(blue) <= 5);
    }
}

pub(super) fn check_gif_and_webp(gif: &[u8], webp: &[u8]) {
    playback(
        gif,
        (32, 24),
        &[
            (500, RED, RED),
            (500, BLUE, RED),
            (500, RED, GREEN),
            (500, WHITE, WHITE),
        ],
    );
    let blue_matte = [127, 127, 247];
    playback(
        webp,
        (32, 24),
        &[
            (10, RED, RED),
            (130, BLUE, RED),
            (260, WHITE, GREEN),
            (800, blue_matte, [0, 120, 120]),
        ]
        .repeat(2),
    );
}

#[test]
fn automatic_visual_input_plays_composed_frames_in_order_and_keeps_a_single_frame_lossless() {
    let mut rig = motion_rig("qwen4-max");
    let segments = pictures(&mut rig, vec![gif(false), webp(), apng(), gif(true)]);
    rig.start();
    rig.push(group_event(19602, 1001, "tester", "", segments));
    let prompt = rig.wait_prompts(1).remove(0);
    let clips = videos(&lock(&rig.model.requests)[0]);
    assert_eq!(clips.len(), 3, "expected GIF, WebP and APNG playback");
    for (file, bytes) in ["gif.avi", "webp.avi", "apng.avi"].into_iter().zip(&clips) {
        media_fixtures::evidence(file, bytes);
    }
    check_gif_and_webp(&clips[0], &clips[1]);
    let blue_matte = [127, 127, 247];
    // The poster is excluded. Background followed by Previous restores a clear left half.
    playback(
        &clips[2],
        (32, 24),
        &[
            (330, RED, RED),
            (340, BLUE, RED),
            (330, GREEN, RED),
            (330, blue_matte, [120, 0, 120]),
            (340, RED, RED),
            (330, BLUE, RED),
            (330, GREEN, RED),
            (340, blue_matte, [120, 0, 120]),
        ],
    );
    assert_eq!(prompt.images.len(), 1);
    let still = STANDARD
        .decode(
            prompt.images[0]
                .strip_prefix("data:image/png;base64,")
                .unwrap(),
        )
        .unwrap();
    media_fixtures::evidence("single-gif.png", &still);
    let pixels = image::load_from_memory(&still).unwrap().into_rgba8();
    assert_eq!(pixels.dimensions(), (32, 24));
    assert_eq!(pixels.get_pixel(8, 12).0, [0, 0, 240, 255]);
    assert_eq!(pixels.get_pixel(24, 12)[3], 0);
    assert!(!prompt.text.contains("不可用"));
}

#[test]
fn automatic_visual_input_omits_incomplete_or_excess_motion_without_losing_a_valid_sibling() {
    let mut rig = motion_rig("qwen3.8-flash");
    let mut incomplete = gif(false);
    incomplete.pop();
    let mut partial = webp();
    partial.pop();
    let mut bad_control = apng();
    // A default poster already consumed IDAT. Another IDAT after the first
    // frame control cannot be part of either the poster or the animation.
    let first_data = bad_control.windows(4).position(|w| w == b"fdAT").unwrap() - 4;
    let mut extra = vec![];
    png_chunk(&mut extra, b"IDAT", &[]);
    bad_control.splice(first_data..first_data, extra);
    let mut invalid_disposal = gif(false);
    let gce = invalid_disposal
        .windows(3)
        .position(|w| w == [0x21, 0xf9, 4])
        .unwrap();
    invalid_disposal[gce + 3] |= 0x1c;
    let mut too_many_samples = gif(false);
    too_many_samples[gce + 4..gce + 6].copy_from_slice(&19_999u16.to_le_bytes());
    let mut memory = gif(false);
    memory[6..10].copy_from_slice(&[0, 16, 0, 16]);
    let mut cumulative = media_fixtures::gif(129, 32, 24);
    cumulative[6..10].copy_from_slice(&[0, 4, 0, 4]);
    let mut too_fast = webp();
    let first = too_fast.windows(4).position(|w| w == b"ANMF").unwrap();
    too_fast[first + 20] = 1;
    let originals = vec![
        media_fixtures::gif(256, 32, 24),
        media_fixtures::gif(257, 32, 24),
        incomplete,
        partial,
        bad_control,
        invalid_disposal,
        too_many_samples,
        memory,
        cumulative,
        too_fast,
        gif(false),
    ];
    let mut segments = pictures(&mut rig, originals);
    let wrong_size = segments.last_mut().unwrap();
    wrong_size["data"]["file_size"] = json!(1);
    let calls = segments.len() - 1;
    rig.start();
    let message = group_event(19603, 1001, "tester", "", segments);
    rig.push(message.clone());
    let prompt = rig.wait_prompts(1).remove(0);
    assert!(prompt.images.is_empty() && prompt.text.contains("不可用"));
    let clips = videos(&lock(&rig.model.requests)[0]);
    assert_eq!(
        clips.len(),
        1,
        "only the complete 256-frame source can play"
    );
    assert_eq!(read_avi(&clips[0], (32, 24)).len(), 256);
    assert_eq!(rig.gateway_calls("get_image"), calls);
    rig.wait_texts(GROUP_KEY, 1);
    let db = rusqlite::Connection::open_with_flags(
        rig.root.join("data/inbound.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert!(wait_for(LONG, || db
        .query_row(
            "SELECT stage FROM inbound_events WHERE event_key=?1",
            [format!("{GROUP_KEY}|message:19603")],
            |row| row.get::<_, String>(0)
        )
        .is_ok_and(|s| s == "handled")));
    drop(db);
    let mut child = rig.candidate.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    rig.start();
    rig.push(message);
    rig.push(group_event(
        19604,
        1001,
        "tester",
        "",
        vec![text_seg("after restart")],
    ));
    rig.wait_prompts(2);
    let followup = lock(&rig.model.requests)[1].to_string();
    assert!(
        followup.contains("after restart")
            && !followup.contains("video_url")
            && !followup.contains(&STANDARD.encode(&clips[0]))
    );
    assert_eq!(rig.gateway_calls("get_image"), calls);
    let next = pictures(&mut rig, vec![gif(false)]);
    rig.push(group_event(19605, 1001, "tester", "", next));
    rig.wait_prompts(3);
    assert_eq!(videos(&lock(&rig.model.requests)[2]).len(), 1);
}

#[test]
fn automatic_visual_input_withdrawal_discards_completed_motion_and_reset_allows_only_fresh_receipts(
) {
    let mut rig = motion_rig("qwen4-max");
    let mut segments = pictures(&mut rig, vec![webp()]);
    segments.insert(
        1,
        json!({"type":"image","data":{"file":"ticket24-hold.gif"}}),
    );
    lock(&rig.gateway).hold_images = true;
    rig.start();
    let message = group_event(19606, 1001, "tester", "", segments);
    rig.push(message.clone());
    // Newest first. The second gateway call proves the first conversion exited.
    assert!(wait_for(LONG, || rig.gateway_calls("get_image") == 2));
    let (status, _) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({
            "conversation":GROUP_KEY,"setting":"conversation.automaticVisualInput","value":false
        })),
    );
    assert_eq!(status, 200);
    assert!(wait_for(Duration::from_secs(5), || !rig
        .model
        .prompts()
        .is_empty()));
    lock(&rig.gateway).hold_images = false;
    assert!(videos(&lock(&rig.model.requests)[0]).is_empty());
    assert!(rig.wait_prompts(1)[0].text.contains("不可用"));
    let (status, _) = rig.console(
        "POST",
        "/api/settings/conversation/reset",
        Some(&json!({
            "conversation":GROUP_KEY,"setting":"conversation.automaticVisualInput"
        })),
    );
    assert_eq!(status, 200);
    rig.push(message);
    let fresh = pictures(&mut rig, vec![webp()]);
    rig.push(group_event(19607, 1001, "tester", "", fresh));
    rig.wait_prompts(2);
    assert_eq!(
        videos(&lock(&rig.model.requests)[1]).len(),
        1,
        "fresh motion after reset"
    );
    assert_eq!(rig.gateway_calls("get_image"), 3);
}
