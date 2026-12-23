//! Muestras leídas de un archivo: lo que usa el reproductor.

use super::cv::PixelBuffer;

/// Tiempo de presentación en unidades de 100 ns (las de Media Foundation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time(pub i64);

/// Segundos de un tiempo.
pub fn seconds(t: Time) -> f64 {
    t.0 as f64 / 1e7
}

/// Un fotograma o un bloque de audio PCM float32 intercalado.
pub struct Sample {
    pub(crate) pts: Time,
    pub(crate) content: Content,
}

pub(crate) enum Content {
    Video(PixelBuffer),
    Audio { pcm: Vec<f32>, channels: usize },
}

/// Lo que el reproductor lee de una muestra.
pub trait SampleBufferExt {
    /// Tiempo de presentación.
    fn pts(&self) -> Time;
    /// Fotogramas de audio (1 en vídeo).
    fn sample_count(&self) -> usize;
    /// Imagen (vídeo).
    fn image(&self) -> Option<PixelBuffer>;
    /// Copia el PCM float32 intercalado en `out`; `false` si no es audio.
    fn copy_f32(&self, out: &mut Vec<f32>) -> bool;
}

impl SampleBufferExt for Sample {
    fn pts(&self) -> Time {
        self.pts
    }

    fn sample_count(&self) -> usize {
        match &self.content {
            Content::Video(_) => 1,
            Content::Audio { pcm, channels } => pcm.len() / (*channels).max(1),
        }
    }

    fn image(&self) -> Option<PixelBuffer> {
        match &self.content {
            Content::Video(image) => Some(image.clone()),
            Content::Audio { .. } => None,
        }
    }

    fn copy_f32(&self, out: &mut Vec<f32>) -> bool {
        out.clear();
        match &self.content {
            Content::Audio { pcm, .. } => {
                out.extend_from_slice(pcm);
                true
            }
            Content::Video(_) => false,
        }
    }
}
