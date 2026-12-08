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
    let rgba = match &raw.fourcc {
        b"YUYV" | b"YUY2" => yuyv_to_rgba(&raw.data, w, h)?,
        b"NV12" => nv12_to_rgba(&raw.data, w, h)?,
        b"MJPG" | b"JPEG" => mjpeg_to_rgba(&raw.data)?,
        // Fallback for packed 24-bit RGB/BGR (e.g. the Guermok's BGR3).
        b"BGR3" => packed24_to_rgba(&raw.data, w, h, true)?,
        b"RGB3" => packed24_to_rgba(&raw.data, w, h, false)?,
        other => {
            return Err(format!(
                "unsupported pixel format '{}'",
                String::from_utf8_lossy(other)
            ))
        }
    };
    // MJPEG carries its own dimensions; trust the decoded buffer length.
    let (ow, oh) = if raw.fourcc == *b"MJPG" || raw.fourcc == *b"JPEG" {
        let px = rgba.len() / 4;
        // width unknown from here; recompute height from known width if matching
        if px == w * h {
            (w, h)
        } else {
            (w, px / w.max(1))
        }
    } else {
        (w, h)
    };
    Ok(DecodedFrame {
        rgba,
        width: ow as u32,
        height: oh as u32,
        captured: raw.captured,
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

fn mjpeg_to_rgba(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut dec = JpegDecoder::new(data);
    let rgb = dec.decode().map_err(|e| format!("MJPEG decode: {e:?}"))?;
    // zune-jpeg default output is RGB (3 bytes/px); expand to RGBA.
    let px = rgb.len() / 3;
    let mut out = vec![0u8; px * 4];
    for i in 0..px {
        out[i * 4] = rgb[i * 3];
        out[i * 4 + 1] = rgb[i * 3 + 1];
        out[i * 4 + 2] = rgb[i * 3 + 2];
        out[i * 4 + 3] = 255;
    }
    Ok(out)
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
