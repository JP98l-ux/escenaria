//! Pinta los frames del preview en la ventana.
//!
//! El frame es BGRA en memoria: se sube como imagen de GPUI una vez por frame
//! nuevo y la anterior se libera del atlas.

use crate::config::Canvas;
use crate::engine::sys::PixelBuffer;
use gpui_kit::{Bounds, Corners, Pixels, RenderImage, Window};
use std::collections::HashMap;
use std::sync::Arc;

/// Última imagen subida de cada lienzo, con el frame del que sale.
#[derive(Default)]
pub struct PreviewPainter {
    shown: HashMap<Canvas, (PixelBuffer, Arc<RenderImage>)>,
    retired: Vec<Arc<RenderImage>>,
}

impl PreviewPainter {
    pub fn paint(&mut self, window: &mut Window, canvas: Canvas, rect: Bounds<Pixels>, frame: &PixelBuffer) {
        // Las imágenes reemplazadas en el frame anterior ya no se pintan.
        for image in self.retired.drain(..) {
            if let Err(e) = window.drop_image(image) {
                log::debug!("Preview: no se pudo liberar la imagen anterior: {e}");
            }
        }
        let image = match self.shown.get(&canvas) {
            Some((shown, image)) if shown == frame => image.clone(),
            _ => {
                let Some(image) = render_image(frame) else { return };
                if let Some((_, old)) = self.shown.insert(canvas, (frame.clone(), image.clone())) {
                    self.retired.push(old);
                }
                image
            }
        };
        if let Err(e) = window.paint_image(rect, rect, Corners::default(), image, 0, false) {
            log::debug!("Preview: no se pudo pintar el frame: {e}");
        }
    }
}

/// Copia un frame BGRA (con su stride) a una imagen compacta de GPUI, que
/// también guarda BGRA.
fn render_image(frame: &PixelBuffer) -> Option<Arc<RenderImage>> {
    let pixels = bgra_pixels(frame)?;
    let buffer = image::RgbaImage::from_raw(frame.width() as u32, frame.height() as u32, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

fn bgra_pixels(frame: &PixelBuffer) -> Option<Vec<u8>> {
    if frame.pixel_format() != platform::cv::format::BGRA {
        return None;
    }
    let lock = frame.lock_read()?;
    let plane = lock.plane(0)?;
    let row = plane.width * 4;
    let mut pixels = Vec::with_capacity(row * plane.height);
    for y in 0..plane.height {
        pixels.extend_from_slice(plane.row(y, row));
    }
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform::cv::{BufferPool, ColorMatrix};

    #[test]
    fn bgra_frames_are_copied_without_row_padding() {
        let pool = BufferPool::new(3, 2, platform::cv::format::BGRA, ColorMatrix::Bt709).unwrap();
        let mut buffer = pool.next_mut().unwrap();
        {
            let mut lock = buffer.lock().unwrap();
            let plane = lock.plane_mut(0).unwrap();
            for (i, byte) in plane.data.iter_mut().enumerate() {
                *byte = (i % 251) as u8;
            }
        }
        let frame = buffer.into_shared();
        let pixels = bgra_pixels(&frame).unwrap();
        assert_eq!(pixels.len(), 3 * 2 * 4);
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        assert_eq!(&pixels[12..24], plane.row(1, 12));
    }

    #[test]
    fn non_bgra_frames_are_skipped() {
        let pool = BufferPool::new(4, 4, platform::cv::format::NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        assert!(bgra_pixels(&pool.next().unwrap()).is_none());
    }
}
