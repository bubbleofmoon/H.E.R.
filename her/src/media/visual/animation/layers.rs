//! Decode each WebP/APNG rectangle with its own image codec. Keep disposal
//! explicit: Previous must restore the canvas *after* the prior disposal.
use super::{Budget, Output};
use crate::media::still::{be32, crc32, le32, png_chunk, take, webp as webp_size};
use image::{imageops, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Rgba, RgbaImage};
use std::io::Cursor;

#[derive(Clone, Copy)]
struct Layer {
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    delay: (u32, u32),
    blend: bool,
    dispose: u8,
}

impl Layer {
    fn render(
        self,
        data: &[u8],
        format: ImageFormat,
        canvas: &mut RgbaImage,
        clear: Rgba<u8>,
        output: &mut Output<'_>,
    ) -> Option<()> {
        output.budget.check().ok()?;
        let (w, h) = canvas.dimensions();
        if self.width == 0
            || self.height == 0
            || self.x.checked_add(self.width)? > w
            || self.y.checked_add(self.height)? > h
        {
            return None;
        }
        let mut reader = ImageReader::with_format(Cursor::new(data), format);
        let mut limits = image::Limits::default();
        // into_decoder leaves the output raster to DynamicImage::from_decoder.
        // prepare budgets that raster by pixel count separately from codec scratch.
        limits.max_alloc = Some(super::CODEC_SCRATCH);
        limits.max_image_width = Some(self.width);
        limits.max_image_height = Some(self.height);
        reader.limits(limits);
        let decoder = reader.into_decoder().ok()?;
        if decoder.dimensions() != (self.width, self.height) {
            return None;
        }
        let layer = DynamicImage::from_decoder(decoder).ok()?.into_rgba8();
        output.budget.check().ok()?;
        let previous = (self.dispose == 2).then(|| canvas.clone());
        if self.blend {
            imageops::overlay(canvas, &layer, self.x.into(), self.y.into());
        } else {
            imageops::replace(canvas, &layer, self.x.into(), self.y.into());
        }
        drop(layer);
        output.push(canvas, self.delay)?;
        if let Some(restore) = previous {
            *canvas = restore;
        } else if self.dispose == 1 {
            for y in self.y..self.y + self.height {
                for x in self.x..self.x + self.width {
                    canvas.put_pixel(x, y, clear);
                }
            }
        }
        Some(())
    }
}

pub(super) fn webp(
    bytes: &[u8],
    (width, height): (u32, u32),
    output: &mut Output<'_>,
) -> Option<()> {
    // complete_webp_frames checked RIFF extents, inner dimensions and entropy
    // allocation limits for every image before the first decoder is allocated.
    let mut chunks = bytes.get(12..)?;
    if !chunks.starts_with(b"VP8X\x0a\0\0\0") || chunks[8] & 0xc3 != 2 || chunks[9..12] != [0; 3] {
        return None;
    }
    take(&mut chunks, 18)?;
    let mut screen = None;
    while !chunks.is_empty() {
        output.budget.check().ok()?;
        let tag = take(&mut chunks, 4)?;
        let n = le32(take(&mut chunks, 4)?)? as usize;
        let data = take(&mut chunks, n)?;
        take(&mut chunks, n % 2)?;
        match tag {
            b"ANIM" if n == 6 && screen.is_none() => {
                let clear = Rgba([data[2], data[1], data[0], data[3]]);
                screen = Some((RgbaImage::from_pixel(width, height, clear), clear));
            }
            b"ANMF" if n >= 16 && data[15] & !3 == 0 => {
                let (canvas, clear) = screen.as_mut()?;
                let field = |i| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], 0]);
                let layer = Layer {
                    width: field(6) + 1,
                    height: field(9) + 1,
                    x: field(0) * 2,
                    y: field(3) * 2,
                    delay: (field(12), 1),
                    blend: data[15] & 2 == 0,
                    dispose: data[15] & 1,
                };
                let mut image = b"RIFF    WEBP".to_vec();
                if data[16..].starts_with(b"ALPH") {
                    image.extend(b"VP8X\x0a\0\0\0\x10\0\0\0");
                    image.extend(&data[6..12]);
                }
                image.extend(&data[16..]);
                let size = image.len() as u32 - 8;
                image[4..8].copy_from_slice(&size.to_le_bytes());
                if webp_size(&image)? != (layer.width, layer.height) {
                    return None;
                }
                layer.render(&image, ImageFormat::WebP, canvas, *clear, output)?;
            }
            b"ICCP" | b"EXIF" | b"XMP " => (),
            _ => return None,
        }
    }
    Some(())
}

pub(super) fn png_count(bytes: &[u8], limit: usize, budget: &Budget<'_>) -> Option<usize> {
    let mut chunks = bytes.get(8..)?;
    loop {
        budget.check().ok()?;
        let (tag, data) = png_chunk(&mut chunks)?;
        match tag {
            b"acTL" if data.len() == 8 => {
                let n = be32(data)? as usize;
                return (1..=limit).contains(&n).then_some(n);
            }
            // The default image's fcTL and acTL may appear in either order
            // before IDAT. The playback pass checks every frame control.
            b"acTL" | b"fdAT" | b"IDAT" | b"IEND" => return None,
            _ => (),
        }
    }
}

fn chunk(image: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    image.extend((data.len() as u32).to_be_bytes());
    let start = image.len();
    image.extend(tag);
    image.extend(data);
    image.extend(crc32(&image[start..]).to_be_bytes());
}

pub(super) fn png(
    bytes: &[u8],
    (width, height): (u32, u32),
    output: &mut Output<'_>,
) -> Option<()> {
    let mut chunks = bytes.get(8..)?;
    let (b"IHDR", header) = png_chunk(&mut chunks)? else {
        return None;
    };
    if header.len() != 13 {
        return None;
    }
    let mut canvas = RgbaImage::new(width, height);
    let mut common = Vec::new();
    let (mut palette, mut alpha) = (false, false);
    let mut active = false;
    let mut sequence = 0;
    let mut default_size = 0;
    let mut idat = false;
    let mut idat_ended = false;
    let mut frame_uses_idat = false;
    let mut control: Option<Layer> = None;
    let mut image = Vec::new();
    let mut has_data = false;
    loop {
        output.budget.check().ok()?;
        let (tag, data) = png_chunk(&mut chunks)?;
        idat_ended |= idat && tag != b"IDAT";
        if matches!(tag, b"fcTL" | b"fdAT") {
            if be32(data)? != sequence {
                return None;
            }
            sequence += 1;
        }
        if matches!(tag, b"fcTL" | b"IEND") {
            if let Some(layer) = control.take() {
                if !has_data {
                    return None;
                }
                chunk(&mut image, b"IEND", &[]);
                layer.render(&image, ImageFormat::Png, &mut canvas, Rgba([0; 4]), output)?;
                image.clear();
                has_data = false;
            }
        }
        match tag {
            b"acTL" if !active && !idat => active = true,
            b"PLTE" if !palette && !alpha && !idat && data.len() <= 768 => {
                chunk(&mut common, b"PLTE", data);
                palette = true;
            }
            b"tRNS" if !alpha && !idat && data.len() <= 256 => {
                chunk(&mut common, b"tRNS", data);
                alpha = true;
            }
            b"fcTL" if data.len() == 26 && data[24] <= 2 && data[25] <= 1 => {
                if output.frames.len() >= output.count {
                    return None;
                }
                frame_uses_idat = !idat;
                let numerator = u16::from_be_bytes([data[20], data[21]]) as u32;
                let denominator = u16::from_be_bytes([data[22], data[23]]) as u32;
                let layer = Layer {
                    width: be32(&data[4..])?,
                    height: be32(&data[8..])?,
                    x: be32(&data[12..])?,
                    y: be32(&data[16..])?,
                    delay: (
                        numerator * 1000,
                        if denominator == 0 { 100 } else { denominator },
                    ),
                    blend: data[25] != 0,
                    dispose: data[24],
                };
                if !idat && (layer.width, layer.height, layer.x, layer.y) != (width, height, 0, 0) {
                    return None;
                }
                control = Some(layer);
            }
            b"IDAT" | b"fdAT" => {
                if tag == b"IDAT" {
                    if !active || idat_ended {
                        return None;
                    }
                    idat = true;
                    default_size += data.len();
                    if control.is_none() {
                        // The default poster is outside the playback sequence.
                        continue;
                    }
                } else if !idat || frame_uses_idat {
                    return None;
                }
                let layer = control?;
                if image.is_empty() {
                    image.extend(&bytes[..8]);
                    let mut hdr = header.to_vec();
                    hdr[..4].copy_from_slice(&layer.width.to_be_bytes());
                    hdr[4..8].copy_from_slice(&layer.height.to_be_bytes());
                    chunk(&mut image, b"IHDR", &hdr);
                    image.extend(&common);
                }
                let compressed = if tag == b"fdAT" { &data[4..] } else { data };
                has_data |= !compressed.is_empty();
                chunk(&mut image, b"IDAT", compressed);
            }
            b"IEND" if default_size > 6 && chunks.is_empty() && data.is_empty() => return Some(()),
            b"acTL" | b"PLTE" | b"tRNS" | b"fcTL" => return None,
            _ if tag[0].is_ascii_lowercase() => (),
            _ => return None,
        }
    }
}
