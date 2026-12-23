//! Imágenes (Windows): frames a PNG con WIC.

use super::cv::{PixelBuffer, format};

/// Coeficientes de YCbCr a RGB: (Cr→R, Cb→G, Cr→G, Cb→B).
const BT601: (f32, f32, f32, f32) = (1.402, 0.344_136, 0.714_136, 1.772);
const BT709: (f32, f32, f32, f32) = (1.5748, 0.187_324, 0.468_124, 1.8556);

/// Guarda un frame (NV12 o BGRA) como PNG.
pub fn write_png(frame: &PixelBuffer, path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("ruta vacía".into());
    }
    let pixels = straight_bgra(frame).ok_or("formato de píxel no soportado")?;
    super::draw::encode_png(frame.width() as u32, frame.height() as u32, &pixels, path)
}

/// Píxeles BGRA sin premultiplicar y sin relleno al final de cada fila, que es
/// lo que espera PNG.
fn straight_bgra(frame: &PixelBuffer) -> Option<Vec<u8>> {
    let (width, height) = (frame.width(), frame.height());
    let lock = frame.lock_read()?;
    let mut out = Vec::with_capacity(width * height * 4);
    match frame.pixel_format() {
        format::BGRA => {
            let plane = lock.plane(0)?;
            for y in 0..height {
                out.extend(plane.row(y, width * 4).as_chunks::<4>().0.iter().flat_map(unpremultiply));
            }
        }
        f @ (format::NV12_VIDEO_RANGE | format::NV12_FULL_RANGE) => {
            let (luma, chroma) = (lock.plane(0)?, lock.plane(1)?);
            let matrix = if frame.is_bt601() { BT601 } else { BT709 };
            let full_range = f == format::NV12_FULL_RANGE;
            for y in 0..height {
                let (luma_row, chroma_row) = (luma.row(y, width), chroma.row(y / 2, width.div_ceil(2) * 2));
                for (x, &l) in luma_row.iter().enumerate() {
                    let (cb, cr) = (chroma_row[x / 2 * 2], chroma_row[x / 2 * 2 + 1]);
                    let [r, g, b] = ycbcr_to_rgb(l, cb, cr, matrix, full_range);
                    out.extend([b, g, r, 255]);
                }
            }
        }
        _ => return None,
    }
    (out.len() == width * height * 4).then_some(out)
}

fn unpremultiply(px: &[u8; 4]) -> [u8; 4] {
    let alpha = px[3];
    if alpha == 0 || alpha == 255 {
        return [px[0], px[1], px[2], alpha];
    }
    let straight = |c: u8| ((u32::from(c) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8;
    [straight(px[0]), straight(px[1]), straight(px[2]), alpha]
}

fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8, (rv, gu, gv, bu): (f32, f32, f32, f32), full_range: bool) -> [u8; 3] {
    let (y, cb, cr) = (f32::from(y), f32::from(cb) - 128.0, f32::from(cr) - 128.0);
    // Rango vídeo: luma 16–235 y croma 16–240 se estiran a 0–255.
    let (y, cb, cr) = if full_range {
        (y, cb, cr)
    } else {
        ((y - 16.0) * 255.0 / 219.0, cb * 255.0 / 224.0, cr * 255.0 / 224.0)
    };
    let clamp = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    [clamp(y + rv * cr), clamp(y - gu * cb - gv * cr), clamp(y + bu * cb)]
}

#[cfg(test)]
mod tests {
    use super::super::cv::{BufferPool, ColorMatrix};
    use super::*;

    fn frame(pixel_format: u32, fill: impl Fn(usize, &mut [u8])) -> PixelBuffer {
        let pool = BufferPool::new(4, 2, pixel_format, ColorMatrix::Bt709).unwrap();
        let mut buffer = pool.next_mut().unwrap();
        {
            let mut lock = buffer.lock().unwrap();
            for index in 0.. {
                let Some(plane) = lock.plane_mut(index) else { break };
                fill(index, plane.data);
            }
        }
        buffer.into_shared()
    }

    #[test]
    fn nv12_video_range_extremes_map_to_black_and_white() {
        assert_eq!(ycbcr_to_rgb(16, 128, 128, BT709, false), [0, 0, 0]);
        assert_eq!(ycbcr_to_rgb(235, 128, 128, BT709, false), [255, 255, 255]);
        assert_eq!(ycbcr_to_rgb(255, 128, 128, BT601, true), [255, 255, 255]);
    }

    #[test]
    fn nv12_pure_red_in_bt709() {
        // Rojo puro BT.709 en rango vídeo: Y 63, Cb 102, Cr 240.
        let [r, g, b] = ycbcr_to_rgb(63, 102, 240, BT709, false);
        assert!(r >= 253 && g <= 2 && b <= 2, "{r} {g} {b}");
    }

    #[test]
    fn nv12_frames_become_opaque_rows_without_padding() {
        let nv12 = frame(format::NV12_VIDEO_RANGE, |plane, data| data.fill(if plane == 0 { 235 } else { 128 }));
        let pixels = straight_bgra(&nv12).unwrap();
        assert_eq!(pixels.len(), 4 * 2 * 4);
        assert!(pixels.as_chunks::<4>().0.iter().all(|px| px == &[255, 255, 255, 255]));
    }

    #[test]
    fn bgra_is_unpremultiplied() {
        // Rojo al 50 % premultiplicado: B 0, G 0, R 128, A 128.
        let bgra = frame(format::BGRA, |_, data| data.as_chunks_mut::<4>().0.iter_mut().for_each(|px| *px = [0, 0, 128, 128]));
        let pixels = straight_bgra(&bgra).unwrap();
        assert_eq!(&pixels[..4], &[0, 0, 255, 128]);
        assert_eq!(unpremultiply(&[9, 9, 9, 0]), [9, 9, 9, 0]);
    }

    #[test]
    fn writes_a_png_that_decodes_back() {
        let bgra = frame(format::BGRA, |_, data| data.as_chunks_mut::<4>().0.iter_mut().for_each(|px| *px = [255, 0, 0, 255]));
        let path = std::env::temp_dir().join(format!("escenaria-png-{}.png", std::process::id()));
        let path = path.to_str().unwrap();
        write_png(&bgra, path).unwrap();
        let image = super::super::draw::decode_file(path).unwrap();
        let _ = std::fs::remove_file(path);
        assert_eq!((image.width, image.height), (4, 2));
        assert_eq!(&image.pixels()[..4], &[255, 0, 0, 255]);
        assert!(write_png(&bgra, "").is_err());
    }
}
