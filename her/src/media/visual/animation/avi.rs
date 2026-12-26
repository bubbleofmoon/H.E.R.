//! A single indexed MJPEG stream. Each held sample is a complete keyframe.
use super::{video, Budget, Frame};
use num_bigint::BigUint;

// APNG delays may have unrelated denominators. With at most 256 u16 denominators
// the common clock needs at most 4096 bits. Never round a frame in isolation.
fn timeline(frames: &[Frame], budget: &Budget<'_>) -> Option<Vec<u32>> {
    let unit: BigUint = frames.iter().map(|f| BigUint::from(f.delay.1)).product();
    let delays: Vec<_> = frames
        .iter()
        .map(|f| {
            let (n, d) = f.delay;
            if n == 0 {
                &unit * 10u32
            } else {
                &unit / d * n
            }
        })
        .collect();
    let cycle: BigUint = delays.iter().sum();
    if cycle > &unit * 7_200_000u32 {
        return None;
    }
    let mut elapsed = BigUint::default();
    let mut last = 0;
    let mut spans = Vec::new();
    let tick = &unit * 10u32;
    let half = &unit * 5u32;
    let minimum = &unit * 2_000u32;
    // Stop at a whole cycle. A short input can have at most 400 positive ticks.
    while elapsed < minimum {
        for delay in &delays {
            budget.check().ok()?;
            elapsed += delay;
            let boundary = u32::try_from((&elapsed + &half) / &tick).ok()?;
            if boundary == last {
                return None;
            }
            spans.push(boundary - last);
            last = boundary;
        }
    }
    Some(spans)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn words(out: &mut Vec<u8>, fields: &[u32]) {
    for field in fields {
        out.extend(field.to_le_bytes());
    }
}

pub(super) fn encode(
    width: u32,
    height: u32,
    frames: &[Frame],
    data: &[u8],
    budget: &Budget<'_>,
) -> Option<Vec<u8>> {
    let spans = timeline(frames, budget)?;
    let step = spans.iter().copied().reduce(gcd)?;
    let count = spans.iter().sum::<u32>() / step;
    let samples = || {
        frames.iter().cycle().zip(&spans).flat_map(|(f, ticks)| {
            std::iter::repeat_n(&data[f.range.clone()], (ticks / step) as usize)
        })
    };

    // RIFF/AVI, hdrl, movi and idx1 cost 232 bytes before the samples.
    let mut size = 232 + 16 * count as usize;
    let mut largest = 0;
    for frame in samples() {
        budget.check().ok()?;
        largest = largest.max(frame.len() as u32);
        size += 8 + frame.len().next_multiple_of(2);
        if size > video::MAX_BYTES {
            return None;
        }
    }
    let mut out = Vec::with_capacity(size);
    out.extend(b"RIFF");
    words(&mut out, &[size as u32 - 8]);
    out.extend(b"AVI LIST");
    words(&mut out, &[192]);
    out.extend(b"hdrlavih");
    words(
        &mut out,
        &[
            56,
            step.checked_mul(10_000)?,
            (largest + 9) * 100 / step,
            0,
            0x10,
            count,
            0,
            1,
            largest,
            width,
            height,
            0,
            0,
            0,
            0,
        ],
    );
    out.extend(b"LIST");
    words(&mut out, &[116]);
    out.extend(b"strlstrh");
    words(&mut out, &[56]);
    out.extend(b"vidsMJPG");
    words(
        &mut out,
        &[
            0,
            0,
            0,
            step,
            100,
            0,
            count,
            largest,
            u32::MAX,
            0,
            0,
            width | height << 16,
        ],
    );
    out.extend(b"strf");
    words(&mut out, &[40, 40, width, height, 1 | 24 << 16]);
    out.extend(b"MJPG");
    words(&mut out, &[width * height * 3, 0, 0, 0, 0]);
    out.extend(b"LIST");
    words(&mut out, &[size as u32 - 228 - 16 * count]);
    out.extend(b"movi");
    for sample in samples() {
        budget.check().ok()?;
        out.extend(b"00dc");
        words(&mut out, &[sample.len() as u32]);
        out.extend_from_slice(sample);
        if !sample.len().is_multiple_of(2) {
            out.push(0);
        }
    }
    out.extend(b"idx1");
    words(&mut out, &[16 * count]);
    let mut offset = 4;
    for sample in samples() {
        budget.check().ok()?;
        out.extend(b"00dc");
        words(&mut out, &[0x10, offset, sample.len() as u32]);
        offset += 8 + sample.len().next_multiple_of(2) as u32;
    }
    Some(out)
}
