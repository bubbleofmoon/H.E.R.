//! Complete, in-memory playback for automatic visual input only.
mod avi;
mod layers;

use super::{video, Budget, Limits, Original};
use crate::media_normalize::{self, DECODE_GATE, MAX_FRAMES, MAX_FRAME_PIXELS, WORK_MEMORY};
use image::{AnimationDecoder, ImageDecoder, ImageEncoder, ImageFormat, RgbaImage};
use std::io::{self, Cursor, Write};

const CODEC_SCRATCH: u64 = 2 * 1024 * 1024;

struct Frame {
    range: std::ops::Range<usize>,
    delay: (u32, u32),
}

struct Output<'a> {
    cap: usize,
    count: usize,
    frames: Vec<Frame>,
    data: Vec<u8>,
    budget: &'a Budget<'a>,
}

impl Write for Output<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.cap - self.data.len() || self.budget.check().is_err() {
            return Err(io::Error::other("animation limit"));
        }
        if self.data.len() + bytes.len() > self.data.capacity() {
            let next = (2 * self.data.capacity())
                .max(self.data.len() + bytes.len())
                .min(self.cap);
            self.data
                .try_reserve_exact(next - self.data.len())
                .map_err(|_| io::Error::other("animation allocation"))?;
        }
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn jpeg(canvas: &RgbaImage, output: &mut Output<'_>) -> Option<()> {
    // Apply a white matte only after the decoder has composed the entire frame.
    let mut rgb = Vec::with_capacity(canvas.len() / 4 * 3);
    for row in canvas.rows() {
        output.budget.check().ok()?;
        for pixel in row {
            let alpha = u16::from(pixel[3]);
            for channel in &pixel.0[..3] {
                rgb.push((255 - ((255 - u16::from(*channel)) * alpha + 127) / 255) as u8);
            }
        }
    }
    output.budget.check().ok()?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(output, 90)
        .encode(
            &rgb,
            canvas.width(),
            canvas.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()
}

impl Output<'_> {
    fn push(&mut self, canvas: &RgbaImage, delay: (u32, u32)) -> Option<()> {
        self.budget.check().ok()?;
        if self.frames.len() >= self.count {
            return None;
        }
        let start = self.data.len();
        if self.count == 1 {
            image::codecs::png::PngEncoder::new(&mut *self)
                .write_image(
                    canvas,
                    canvas.width(),
                    canvas.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .ok()?;
        } else {
            jpeg(canvas, self)?;
        }
        self.frames.push(Frame {
            range: start..self.data.len(),
            delay,
        });
        self.budget.check().ok()
    }
}

fn gif(bytes: &[u8], size: (u32, u32), output: &mut Output<'_>) -> Option<()> {
    let mut decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).ok()?;
    let mut bounds = image::Limits::default();
    bounds.max_alloc = Some(128 * 1024 * 1024);
    decoder.set_limits(bounds).ok()?;
    if decoder.dimensions() != size {
        return None;
    }
    let mut decoded = decoder.into_frames();
    for _ in 0..output.count {
        output.budget.check().ok()?;
        let frame = decoded.next()?.ok()?;
        output.push(frame.buffer(), frame.delay().numer_denom_ms())?;
    }
    decoded.next().is_none().then_some(())
}

pub(super) fn prepare(bytes: &[u8], limits: Limits, budget: &Budget<'_>) -> Option<Original> {
    let format = image::guess_format(bytes).ok()?;
    let (w, h) = media_normalize::image_dimensions(bytes)?;
    let pixels = w.checked_mul(h)?;
    if w.max(h) > 16_384 || !(1..=limits.pixels.min(64_000_000)).contains(&pixels) {
        return None;
    }
    let limit = MAX_FRAMES.min((MAX_FRAME_PIXELS / pixels) as usize);
    let (width, height) = (w as u32, h as u32);
    let size = (width, height);
    let count = match format {
        ImageFormat::Gif => media_normalize::complete_gif_frames(bytes, w, h, limit)?,
        ImageFormat::WebP => media_normalize::complete_webp_frames(bytes, w, h, limit)?,
        ImageFormat::Png => layers::png_count(bytes, limit, budget)?,
        _ => return None,
    };
    let (cap, avi_cap) = if count == 1 {
        if w.min(h) <= 10 || w.max(h) > 7680 || w.min(h) > 4320 || w.max(h) > w.min(h) * 200 {
            return None;
        }
        ((super::MAX_URI - 22) / 4 * 3, 0)
    } else {
        (video::MAX_BYTES, video::MAX_BYTES)
    };
    // Canvas, disposal, decoded rectangle, color conversion and codec buffers.
    // Include the source, a rebuilt subimage, compressed frames and final AVI.
    let work = pixels * if format == ImageFormat::Png { 24 } else { 16 }
        + bytes.len() as u64 * 3
        + cap as u64
        + avi_cap as u64
        + CODEC_SCRATCH;
    if work > WORK_MEMORY {
        return None;
    }
    let _guard = DECODE_GATE.try_lock().ok()?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        budget.check().ok()?;
        let mut output = Output {
            count,
            cap,
            data: Vec::new(),
            frames: Vec::with_capacity(count),
            budget,
        };
        match format {
            ImageFormat::Gif => gif(bytes, size, &mut output)?,
            ImageFormat::WebP => layers::webp(bytes, size, &mut output)?,
            ImageFormat::Png => layers::png(bytes, size, &mut output)?,
            _ => return None,
        }
        if output.frames.len() != count {
            return None;
        }
        if count == 1 {
            return Some(Original {
                source_len: bytes.len(),
                bytes: output.data,
                mime: "image/png",
                width,
                height,
                kind: super::Kind::Image,
            });
        }
        let movie = avi::encode(width, height, &output.frames, &output.data, budget)?;
        Original::video(bytes.len(), movie, limits, budget)
    }))
    .ok()?
}
