//! Pixel-format decoders to RGBA8. YUYV and NV12 use BT.601 limited-range
//! integer conversion; MJPEG uses zune-jpeg. Output is tightly packed RGBA
//! (width*height*4) ready for GPU upload.
//!
//! Stride shortcut: assumes packed scanlines (stride == width*bpp), which is
//! the normal UVC case. Upgrade to honoring Format::stride if a device pads.

use crate::frame::{DecodedFrame, RawFrame};
use zune_jpeg::JpegDecoder;

pub fn decode(raw: RawFrame) -> Result<DecodedFrame, String> {
    let (w, h) = (raw.width as usize, raw.height as usize);
    // MJPEG carries its own dimensions (and may differ from the requested
    // size); the raw formats use the negotiated size.
    let (rgba, ow, oh) = match &raw.fourcc {
        b"YUYV" | b"YUY2" => (yuyv_to_rgba(&raw.data, w, h)?, w as u32, h as u32),
        b"NV12" => (nv12_to_rgba(&raw.data, w, h)?, w as u32, h as u32),
        b"MJPG" | b"JPEG" => mjpeg_to_rgba(&raw.data)?,
        // Fallback for packed 24-bit RGB/BGR (e.g. the Guermok's BGR3).
        b"BGR3" => (packed24_to_rgba(&raw.data, w, h, true)?, w as u32, h as u32),
        b"RGB3" => (
            packed24_to_rgba(&raw.data, w, h, false)?,
            w as u32,
            h as u32,
        ),
        other => {
            return Err(format!(
                "unsupported pixel format '{}'",
                String::from_utf8_lossy(other)
            ))
        }
    };
    Ok(DecodedFrame {
        rgba,
        width: ow,
        height: oh,
        captured: raw.captured,
        seq: raw.seq,
    })
}

#[inline]
fn clamp8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// BT.601 limited-range YCbCr -> RGB for one pixel.
#[inline]
fn ycbcr_rgb(y: i32, u: i32, v: i32) -> (u8, u8, u8) {
    let c = y - 16;
    let d = u - 128;
    let e = v - 128;
    let r = clamp8((298 * c + 409 * e + 128) >> 8);
    let g = clamp8((298 * c - 100 * d - 208 * e + 128) >> 8);
    let b = clamp8((298 * c + 516 * d + 128) >> 8);
    (r, g, b)
}

fn yuyv_to_rgba(data: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let need = w * h * 2;
    if data.len() < need {
        return Err(format!("YUYV short buffer: {} < {}", data.len(), need));
    }
    let mut out = vec![0u8; w * h * 4];
    // Each 4-byte group = Y0 U Y1 V -> two pixels.
    let (groups, _rem) = data[..need].as_chunks::<4>();
    for (pair, chunk) in groups.iter().enumerate() {
        let y0 = chunk[0] as i32;
        let u = chunk[1] as i32;
        let y1 = chunk[2] as i32;
        let v = chunk[3] as i32;
        let (r0, g0, b0) = ycbcr_rgb(y0, u, v);
        let (r1, g1, b1) = ycbcr_rgb(y1, u, v);
        let o = pair * 8;
        out[o..o + 8].copy_from_slice(&[r0, g0, b0, 255, r1, g1, b1, 255]);
    }
    Ok(out)
}

fn nv12_to_rgba(data: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let y_size = w * h;
    let need = y_size + y_size / 2;
    if data.len() < need {
        return Err(format!("NV12 short buffer: {} < {}", data.len(), need));
    }
    let (y_plane, uv_plane) = data.split_at(y_size);
    let mut out = vec![0u8; w * h * 4];
    for row in 0..h {
        for col in 0..w {
            let y = y_plane[row * w + col] as i32;
            // UV plane is 2x2 subsampled, interleaved U,V.
            let uv_idx = (row / 2) * w + (col / 2) * 2;
            let u = uv_plane[uv_idx] as i32;
            let v = uv_plane[uv_idx + 1] as i32;
            let (r, g, b) = ycbcr_rgb(y, u, v);
            let o = (row * w + col) * 4;
            out[o..o + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    Ok(out)
}

/// Packed 24-bit BGR (bgr=true) or RGB (bgr=false) -> RGBA.
fn packed24_to_rgba(data: &[u8], w: usize, h: usize, bgr: bool) -> Result<Vec<u8>, String> {
    let need = w * h * 3;
    if data.len() < need {
        return Err(format!("packed24 short buffer: {} < {}", data.len(), need));
    }
    let mut out = vec![0u8; w * h * 4];
    let (groups, _rem) = data[..need].as_chunks::<3>();
    for (i, px) in groups.iter().enumerate() {
        let (r, g, b) = if bgr {
            (px[2], px[1], px[0])
        } else {
            (px[0], px[1], px[2])
        };
        let o = i * 4;
        out[o..o + 4].copy_from_slice(&[r, g, b, 255]);
    }
    Ok(out)
}

fn mjpeg_to_rgba(data: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;

    // Non-strict: tolerate the slightly off-spec / occasionally truncated
    // MJPEG frames a USB capture card emits instead of hard-failing. Ask for
    // RGBA directly so there is no RGB->RGBA expansion pass.
    let opts = DecoderOptions::new_fast()
        .set_strict_mode(false)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut dec = JpegDecoder::new_with_options(data, opts);
    let pixels = dec.decode().map_err(|e| format!("MJPEG decode: {e:?}"))?;
    let info = dec.info().ok_or("MJPEG: no image info")?;
    let (w, h) = (info.width as usize, info.height as usize);

    // Normalize to RGBA regardless of what the decoder actually produced.
    let rgba = match pixels.len() {
        n if n == w * h * 4 => pixels,
        n if n == w * h * 3 => {
            let mut out = vec![0u8; w * h * 4];
            let (groups, _rem) = pixels.as_chunks::<3>();
            for (i, px) in groups.iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        n => return Err(format!("MJPEG: unexpected {n} bytes for {w}x{h}")),
    };
    Ok((rgba, w as u32, h as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yuyv_white_and_black() {
        // Y=235 (white, limited range), neutral chroma -> ~white.
        let white = [235u8, 128, 235, 128];
        let out = yuyv_to_rgba(&white, 2, 1).unwrap();
        assert!(
            out[0] > 250 && out[1] > 250 && out[2] > 250,
            "{:?}",
            &out[..4]
        );
        assert_eq!(out[3], 255);
        // Y=16 (black) -> ~0.
        let black = [16u8, 128, 16, 128];
        let out = yuyv_to_rgba(&black, 2, 1).unwrap();
        assert!(out[0] < 5 && out[1] < 5 && out[2] < 5);
    }

    #[test]
    fn yuyv_short_buffer_errs() {
        assert!(yuyv_to_rgba(&[0, 0], 2, 1).is_err());
    }

    #[test]
    fn nv12_size_and_alpha() {
        let w = 2;
        let h = 2;
        let mut data = vec![128u8; w * h]; // Y
        data.extend_from_slice(&[128, 128]); // one UV pair
        let out = nv12_to_rgba(&data, w, h).unwrap();
        assert_eq!(out.len(), w * h * 4);
        assert_eq!(out[3], 255);
    }
}
