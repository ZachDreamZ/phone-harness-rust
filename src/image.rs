//! Pure-Rust image processing built on `miniz_oxide` (zero extra crates):
//! - Full 8-bit PNG decoder (grayscale, RGB, palette, GA, RGBA) -> RGBA8 buffer
//! - Fast PNG encoder (CRC32 + Sub-filtered zlib deflate level 2)
//! - Box/bilinear downscaler for 4x-8x smaller vision payloads
//! - Region cropper
//! - Native Set-of-Marks (SoM) annotator with crisp bounding boxes & numbered pill badges
//! - Fast perceptual frame diff (16x16 block MAD + changed ratio) for visual change/settle detection

use crate::xml::Element;
use std::sync::OnceLock;

/// Decoded RGBA8 image buffer.
#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    /// Packed `R, G, B, A` bytes (`width * height * 4`).
    pub data: Vec<u8>,
}

impl RgbaImage {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    #[inline]
    pub fn set_pixel(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if rgba[3] == 255 {
            self.data[off..off + 4].copy_from_slice(&rgba);
        } else if rgba[3] > 0 {
            let a = rgba[3] as u32;
            let inv = 255 - a;
            for (dst, &src) in self.data[off..off + 3].iter_mut().zip(&rgba[..3]) {
                *dst = ((src as u32 * a + *dst as u32 * inv) / 255) as u8;
            }
            self.data[off + 3] = 255;
        }
    }

    /// Blend a filled rectangle (clamped to image bounds).
    pub fn fill_rect(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgba: [u8; 4]) {
        let sx = x1.max(0).min(self.width as i32);
        let sy = y1.max(0).min(self.height as i32);
        let ex = x2.max(0).min(self.width as i32);
        let ey = y2.max(0).min(self.height as i32);
        for y in sy..ey {
            for x in sx..ex {
                self.set_pixel(x, y, rgba);
            }
        }
    }

    /// Draw a rectangle outline with given stroke thickness.
    pub fn stroke_rect(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, thick: i32, rgba: [u8; 4]) {
        let t = thick.max(1);
        self.fill_rect(x1, y1, x2, y1 + t, rgba);
        self.fill_rect(x1, y2 - t, x2, y2, rgba);
        self.fill_rect(x1, y1, x1 + t, y2, rgba);
        self.fill_rect(x2 - t, y1, x2, y2, rgba);
    }
}

/// Decode a standard non-interlaced 8-bit PNG into an `RgbaImage`.
pub fn decode_png_rgba(bytes: &[u8]) -> Result<RgbaImage, String> {
    if bytes.len() < 33 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("not a valid PNG header".to_string());
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(len);
        if data_end + 4 > bytes.len() {
            return Err("truncated PNG chunk".to_string());
        }
        let chunk = &bytes[data_start..data_end];
        match kind {
            b"IHDR" => {
                if chunk.len() < 13 {
                    return Err("truncated IHDR chunk".to_string());
                }
                width = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                height = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                bit_depth = chunk[8];
                color_type = chunk[9];
                interlace = chunk[12];
            }
            b"PLTE" => {
                for rgb in chunk.chunks_exact(3) {
                    palette.push([rgb[0], rgb[1], rgb[2]]);
                }
            }
            b"tRNS" => trns.extend_from_slice(chunk),
            b"IDAT" => idat.extend_from_slice(chunk),
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4;
    }

    if width == 0 || height == 0 {
        return Err("PNG missing IHDR or zero dimensions".to_string());
    }
    if bit_depth != 8 || interlace != 0 {
        return Err(format!(
            "unsupported PNG format (bit_depth={}, interlace={})",
            bit_depth, interlace
        ));
    }
    let bpp: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        other => return Err(format!("unsupported PNG color_type {}", other)),
    };

    let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(&idat)
        .map_err(|e| format!("PNG zlib inflate failed: {:?}", e))?;
    let row_bytes = (width as usize) * bpp;
    let stride = row_bytes + 1;
    let expected = stride.saturating_mul(height as usize);
    if inflated.len() < expected {
        return Err(format!(
            "PNG pixel data truncated ({} < {})",
            inflated.len(),
            expected
        ));
    }

    let mut prev = vec![0u8; row_bytes];
    let mut curr = vec![0u8; row_bytes];
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];

    for y in 0..height as usize {
        let row = &inflated[y * stride..(y + 1) * stride];
        let filter = row[0];
        let src = &row[1..];
        for i in 0..row_bytes {
            let a = if i >= bpp { curr[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            curr[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(a),
                2 => src[i].wrapping_add(b),
                3 => src[i].wrapping_add(((a as u16 + b as u16) / 2) as u8),
                4 => src[i].wrapping_add(paeth(a, b, c)),
                other => return Err(format!("unsupported PNG filter {}", other)),
            };
        }

        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        match color_type {
            6 => dst_row.copy_from_slice(&curr),
            2 => {
                for x in 0..width as usize {
                    dst_row[x * 4] = curr[x * 3];
                    dst_row[x * 4 + 1] = curr[x * 3 + 1];
                    dst_row[x * 4 + 2] = curr[x * 3 + 2];
                    dst_row[x * 4 + 3] = 255;
                }
            }
            0 => {
                for x in 0..width as usize {
                    let g = curr[x];
                    dst_row[x * 4] = g;
                    dst_row[x * 4 + 1] = g;
                    dst_row[x * 4 + 2] = g;
                    dst_row[x * 4 + 3] = 255;
                }
            }
            4 => {
                for x in 0..width as usize {
                    let g = curr[x * 2];
                    dst_row[x * 4] = g;
                    dst_row[x * 4 + 1] = g;
                    dst_row[x * 4 + 2] = g;
                    dst_row[x * 4 + 3] = curr[x * 2 + 1];
                }
            }
            3 => {
                for x in 0..width as usize {
                    let idx = curr[x] as usize;
                    let rgb = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    let a = trns.get(idx).copied().unwrap_or(255);
                    dst_row[x * 4] = rgb[0];
                    dst_row[x * 4 + 1] = rgb[1];
                    dst_row[x * 4 + 2] = rgb[2];
                    dst_row[x * 4 + 3] = a;
                }
            }
            _ => unreachable!(),
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    Ok(RgbaImage {
        width,
        height,
        data: rgba,
    })
}

/// Encode an `RgbaImage` as a compact RGB PNG (drops opaque alpha channel for ~25% smaller files
/// and uses Sub scanline filter + fast deflate level 2).
pub fn encode_png_rgb(img: &RgbaImage) -> Vec<u8> {
    let w = img.width as usize;
    let h = img.height as usize;
    let row_bytes = w * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * h);
    for y in 0..h {
        raw.push(1u8); // Filter type 1 = Sub
        let src_row = &img.data[y * w * 4..(y + 1) * w * 4];
        let mut prev_r = 0u8;
        let mut prev_g = 0u8;
        let mut prev_b = 0u8;
        for x in 0..w {
            let r = src_row[x * 4];
            let g = src_row[x * 4 + 1];
            let b = src_row[x * 4 + 2];
            raw.push(r.wrapping_sub(prev_r));
            raw.push(g.wrapping_sub(prev_g));
            raw.push(b.wrapping_sub(prev_b));
            prev_r = r;
            prev_g = g;
            prev_b = b;
        }
    }

    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 2);
    let mut out = Vec::with_capacity(64 + compressed.len());
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&img.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&img.height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // RGB color type
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &compressed);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Crop `[x1, y1, x2, y2]` from an `RgbaImage` (bounds clamped).
pub fn crop_rgba(img: &RgbaImage, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<RgbaImage, String> {
    let sx = x1.max(0).min(img.width as i32) as usize;
    let sy = y1.max(0).min(img.height as i32) as usize;
    let ex = x2.max(0).min(img.width as i32) as usize;
    let ey = y2.max(0).min(img.height as i32) as usize;
    if ex <= sx || ey <= sy {
        return Err(format!(
            "invalid crop rectangle [{},{},{},{}] for {}x{} image",
            x1, y1, x2, y2, img.width, img.height
        ));
    }
    let nw = ex - sx;
    let nh = ey - sy;
    let mut out = RgbaImage::new(nw as u32, nh as u32);
    let src_w = img.width as usize;
    for y in 0..nh {
        let src_off = ((sy + y) * src_w + sx) * 4;
        let dst_off = (y * nw) * 4;
        out.data[dst_off..dst_off + nw * 4].copy_from_slice(&img.data[src_off..src_off + nw * 4]);
    }
    Ok(out)
}

/// Fast bilinear downscaler preserving aspect ratio when `img.width > max_width`.
pub fn resize_max_width(img: &RgbaImage, max_width: u32) -> RgbaImage {
    if max_width == 0 || img.width <= max_width {
        return img.clone();
    }
    let new_w = max_width.max(1);
    let new_h = ((img.height as u64 * new_w as u64) / img.width as u64).max(1) as u32;
    let mut out = RgbaImage::new(new_w, new_h);
    let sx_ratio = (img.width as f32) / (new_w as f32);
    let sy_ratio = (img.height as f32) / (new_h as f32);
    let sw = img.width as usize;
    let sh = img.height as usize;

    for ny in 0..new_h as usize {
        let fy = (ny as f32 + 0.5) * sy_ratio - 0.5;
        let y0 = (fy.floor().max(0.0) as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy - y0 as f32).clamp(0.0, 1.0);
        let iwy = 1.0 - wy;

        for nx in 0..new_w as usize {
            let fx = (nx as f32 + 0.5) * sx_ratio - 0.5;
            let x0 = (fx.floor().max(0.0) as usize).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            let wx = (fx - x0 as f32).clamp(0.0, 1.0);
            let iwx = 1.0 - wx;

            let o00 = (y0 * sw + x0) * 4;
            let o10 = (y0 * sw + x1) * 4;
            let o01 = (y1 * sw + x0) * 4;
            let o11 = (y1 * sw + x1) * 4;
            let dst = (ny * new_w as usize + nx) * 4;
            for c in 0..4 {
                let top = img.data[o00 + c] as f32 * iwx + img.data[o10 + c] as f32 * wx;
                let bot = img.data[o01 + c] as f32 * iwx + img.data[o11 + c] as f32 * wx;
                out.data[dst + c] = (top * iwy + bot * wy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Render crisp Set-of-Marks (SoM) bounding boxes and numbered pill badges `[1]..[N]`
/// directly onto the image for interactive elements.
pub fn render_som_overlay(img: &mut RgbaImage, elements: &[Element]) -> usize {
    const PALETTE: [[u8; 4]; 6] = [
        [0, 210, 255, 255],   // cyan
        [255, 115, 0, 255],   // orange
        [50, 235, 90, 255],   // lime
        [255, 50, 165, 255],  // magenta
        [255, 215, 0, 255],   // gold
        [110, 140, 255, 255], // periwinkle
    ];

    let scale = if img.width >= 900 { 2 } else { 1 };
    let border = if img.width >= 900 { 3 } else { 2 };
    let mut drawn = 0usize;

    for (idx, el) in elements.iter().enumerate() {
        if !el.is_interactive() || !el.has_nonempty_bounds() {
            continue;
        }
        let (x1, y1, x2, y2) = el.bounds;
        // Skip full-screen containers that obscure everything unless they have text.
        if (x2 - x1) >= (img.width as i32 - 8)
            && (y2 - y1) >= (img.height as i32 - 120)
            && el.label().is_empty()
        {
            continue;
        }
        let color = if el.editable {
            [40, 140, 255, 255]
        } else {
            PALETTE[drawn % PALETTE.len()]
        };

        img.stroke_rect(x1, y1, x2, y2, border, color);

        let tag = (idx + 1).to_string();
        let char_w = 5 * scale;
        let char_h = 7 * scale;
        let gap = scale;
        let pad_x = 3 * scale;
        let pad_y = 2 * scale;
        let text_w = (tag.len() as i32) * (char_w + gap) - gap;
        let pill_w = text_w + pad_x * 2;
        let pill_h = char_h + pad_y * 2;

        let px = x1.max(0).min((img.width as i32) - pill_w);
        let py = if y1 >= pill_h {
            y1 - pill_h + border
        } else {
            y1.max(0).min((img.height as i32) - pill_h)
        };

        // Dark outline + colored pill + crisp high-contrast black/white digits.
        img.fill_rect(
            px - 1,
            py - 1,
            px + pill_w + 1,
            py + pill_h + 1,
            [0, 0, 0, 220],
        );
        img.fill_rect(px, py, px + pill_w, py + pill_h, color);

        let fg = [12, 12, 14, 255];
        let mut cx = px + pad_x;
        let cy = py + pad_y;
        for ch in tag.chars() {
            draw_digit_5x7(img, cx, cy, ch, scale, fg);
            cx += char_w + gap;
        }
        drawn += 1;
        if drawn >= 120 {
            break;
        }
    }
    drawn
}

/// Fast perceptual frame difference score in `[0.0, 1.0]` using a 32x32 sample grid.
/// Returns `(mean_abs_diff_norm, changed_grid_ratio)`.
pub fn frame_diff_score(a: &RgbaImage, b: &RgbaImage) -> (f64, f64) {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return (1.0, 1.0);
    }
    let grid = 32usize;
    let mut sum_diff = 0.0f64;
    let mut changed = 0usize;
    let total = grid * grid;
    for gy in 0..grid {
        let ay = ((gy * a.height as usize) / grid).min(a.height as usize - 1);
        let by = ((gy * b.height as usize) / grid).min(b.height as usize - 1);
        for gx in 0..grid {
            let ax = ((gx * a.width as usize) / grid).min(a.width as usize - 1);
            let bx = ((gx * b.width as usize) / grid).min(b.width as usize - 1);
            let ao = (ay * a.width as usize + ax) * 4;
            let bo = (by * b.width as usize + bx) * 4;
            let dr = (a.data[ao] as i32 - b.data[bo] as i32).abs();
            let dg = (a.data[ao + 1] as i32 - b.data[bo + 1] as i32).abs();
            let db = (a.data[ao + 2] as i32 - b.data[bo + 2] as i32).abs();
            let cell = (dr + dg + db) as f64 / (3.0 * 255.0);
            sum_diff += cell;
            if cell > 0.04 {
                changed += 1;
            }
        }
    }
    (sum_diff / total as f64, changed as f64 / total as f64)
}

/// Transform a PNG byte slice with optional SoM overlay, crop, and max_width downscaling.
/// Returns `(processed_png_bytes, final_width, final_height, som_boxes_drawn)`.
pub fn process_screenshot_png(
    raw_png: &[u8],
    som_elements: Option<&[Element]>,
    crop: Option<(i32, i32, i32, i32)>,
    max_width: Option<u32>,
) -> Result<(Vec<u8>, u32, u32, usize), String> {
    let needs_work = som_elements.is_some() || crop.is_some() || max_width.unwrap_or(0) > 0;
    if !needs_work {
        let (w, h) = peek_png_dimensions(raw_png).unwrap_or((0, 0));
        return Ok((raw_png.to_vec(), w, h, 0));
    }
    let mut img = decode_png_rgba(raw_png)?;
    let som_drawn = match som_elements {
        Some(els) => render_som_overlay(&mut img, els),
        None => 0,
    };
    if let Some((x1, y1, x2, y2)) = crop {
        img = crop_rgba(&img, x1, y1, x2, y2)?;
    }
    if let Some(mw) = max_width
        && mw > 0
        && img.width > mw
    {
        img = resize_max_width(&img, mw);
    }
    let encoded = encode_png_rgb(&img);
    Ok((encoded, img.width, img.height, som_drawn))
}

pub fn peek_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

fn draw_digit_5x7(img: &mut RgbaImage, x: i32, y: i32, ch: char, scale: i32, color: [u8; 4]) {
    let glyph: [u8; 7] = match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        _ => [0, 0, 0, 0, 0, 0, 0],
    };
    for (row_idx, &bits) in glyph.iter().enumerate() {
        for col in 0..5 {
            if (bits >> (4 - col)) & 1 == 1 {
                let px = x + col * scale;
                let py = y + (row_idx as i32) * scale;
                img.fill_rect(px, py, px + scale, py + scale, color);
            }
        }
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn crc32_table() -> &'static [u32; 256] {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        table
    })
}

fn crc32_png(kind: &[u8; 4], data: &[u8]) -> u32 {
    let table = crc32_table();
    let mut crc = 0xffff_ffffu32;
    for &b in kind.iter().chain(data.iter()) {
        crc = table[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32_png(kind, data).to_be_bytes());
}
