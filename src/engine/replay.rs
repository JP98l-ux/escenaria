//! Últimos segundos ya codificados, en memoria, para guardarlos como clip.
//!
//! No codifica ni copia nada: guarda referencias a los mismos paquetes que van
//! al directo o a la grabación. Sólo se escribe en disco al guardar un clip.

use super::flv::{MediaPacket, PacketKind, StreamInfo};
use super::recorder::{Clip, records};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};

/// Tope de memoria: con un bitrate muy alto el clip sale más corto.
pub const MAX_BYTES: usize = 512 * 1024 * 1024;

pub struct ReplayBuffer {
    info: StreamInfo,
    duration_ms: AtomicU32,
    ring: Mutex<Ring>,
}

/// Principio de un tramo que se puede reproducir por sí solo.
struct Keyframe {
    ts_ms: u32,
    /// Posición desde que empezó el búfer (`Ring::first` es la del primer paquete).
    at: usize,
}

#[derive(Default)]
struct Ring {
    /// Cabeceras de códec vigentes al principio de `packets`.
    headers: Vec<MediaPacket>,
    /// Empieza siempre por un fotograma clave.
    packets: VecDeque<MediaPacket>,
    keyframes: VecDeque<Keyframe>,
    first: usize,
    bytes: usize,
    last_video_ms: u32,
}

impl ReplayBuffer {
    pub fn new(info: StreamInfo, seconds: u32) -> Self {
        Self { info, duration_ms: AtomicU32::new(seconds * 1000), ring: Mutex::default() }
    }

    /// Cambia la duración sin perder lo guardado.
    pub fn set_seconds(&self, seconds: u32) {
        self.duration_ms.store(seconds * 1000, Ordering::Relaxed);
    }

    pub fn push(&self, pkt: &MediaPacket) {
        if records(pkt) {
            self.ring.lock().push(pkt, self.duration_ms.load(Ordering::Relaxed), MAX_BYTES);
        }
    }

    /// Segundos de vídeo disponibles.
    pub fn seconds(&self) -> u32 {
        self.ring.lock().span_ms() / 1000
    }

    /// Lo guardado ahora mismo; `None` si aún no hay ningún fotograma clave.
    /// Sólo copia referencias: no frena al codificador.
    pub fn snapshot(&self) -> Option<Clip> {
        let ring = self.ring.lock();
        (!ring.keyframes.is_empty()).then(|| Clip {
            info: self.info,
            packets: ring.headers.iter().chain(&ring.packets).cloned().collect(),
        })
    }
}

impl Ring {
    fn push(&mut self, pkt: &MediaPacket, duration_ms: u32, max_bytes: usize) {
        let keyframe = pkt.kind == PacketKind::Video && pkt.keyframe && !pkt.header;
        if self.keyframes.is_empty() && !keyframe {
            if pkt.header {
                self.set_header(pkt.clone());
            }
            return;
        }
        if keyframe {
            self.keyframes.push_back(Keyframe { ts_ms: pkt.ts_ms, at: self.first + self.packets.len() });
        }
        if pkt.kind == PacketKind::Video && !pkt.header {
            self.last_video_ms = pkt.ts_ms;
        }
        self.bytes += pkt.data.len();
        self.packets.push_back(pkt.clone());
        while self.keyframes.len() > 1 && (self.last_video_ms.wrapping_sub(self.keyframes[1].ts_ms) >= duration_ms || self.bytes > max_bytes) {
            self.drop_first_group();
        }
    }

    fn span_ms(&self) -> u32 {
        self.keyframes.front().map_or(0, |first| self.last_video_ms.wrapping_sub(first.ts_ms))
    }

    fn set_header(&mut self, pkt: MediaPacket) {
        self.headers.retain(|h| h.kind != pkt.kind);
        self.headers.push(pkt);
    }

    /// Suelta hasta el segundo fotograma clave. El vídeo sale del codificador
    /// más tarde que su audio: el que ya pertenece al tramo siguiente se queda.
    fn drop_first_group(&mut self) {
        self.keyframes.pop_front();
        let Some(next) = self.keyframes.front() else { return };
        let (start_ms, count) = (next.ts_ms, next.at - self.first);
        let mut early_audio = Vec::new();
        for pkt in self.packets.drain(..count).collect::<Vec<_>>() {
            if pkt.header {
                self.bytes -= pkt.data.len();
                self.set_header(pkt);
            } else if pkt.kind == PacketKind::Audio && pkt.ts_ms.wrapping_sub(start_ms) as i32 >= 0 {
                early_audio.push(pkt);
            } else {
                self.bytes -= pkt.data.len();
            }
        }
        self.first += count - early_audio.len();
        // Detrás del fotograma clave, que es por donde empieza el clip.
        if let Some(key) = self.packets.pop_front() {
            for pkt in early_audio.into_iter().rev() {
                self.packets.push_front(pkt);
            }
            self.packets.push_front(key);
        }
        if let Some(next) = self.keyframes.front_mut() {
            next.at = self.first;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::flv;
    use crate::engine::music::RECORDED_AUDIO;

    const GOP: u32 = 30;
    /// Lo que tarda el vídeo en salir del codificador respecto a su audio.
    const VIDEO_DELAY_FRAMES: u32 = 3;

    fn video(frame: u32) -> MediaPacket {
        flv::video_frame(&[7; 100], frame.is_multiple_of(GOP), frame * 33, 0, false)
    }

    fn audio(ts_ms: u32) -> MediaPacket {
        flv::audio_frame_track(&[9; 20], ts_ms, RECORDED_AUDIO)
    }

    fn filled(frames: u32, duration_ms: u32, max_bytes: usize) -> Ring {
        let mut ring = Ring::default();
        ring.push(&flv::audio_sequence_header(), duration_ms, max_bytes);
        for frame in 0..frames {
            ring.push(&audio(frame * 33), duration_ms, max_bytes);
            if let Some(frame) = frame.checked_sub(VIDEO_DELAY_FRAMES) {
                ring.push(&video(frame), duration_ms, max_bytes);
            }
        }
        ring
    }

    fn assert_consistent(ring: &Ring) {
        assert_eq!(ring.bytes, ring.packets.iter().map(|p| p.data.len()).sum::<usize>());
        for key in &ring.keyframes {
            let pkt = &ring.packets[key.at - ring.first];
            assert!(pkt.keyframe && pkt.kind == PacketKind::Video && pkt.ts_ms == key.ts_ms);
        }
        assert_eq!(ring.keyframes[0].at, ring.first);
    }

    #[test]
    fn keeps_the_last_seconds_from_a_keyframe() {
        let ring = filled(1000, 5_000, usize::MAX);
        assert_consistent(&ring);
        let span = ring.span_ms();
        assert!((5_000..5_000 + 33 * GOP).contains(&span), "{span} ms");
        assert_eq!(ring.headers.len(), 1, "la cabecera AAC se conserva");
    }

    #[test]
    fn audio_ahead_of_the_first_keyframe_is_not_lost() {
        let ring = filled(1000, 5_000, usize::MAX);
        let start = ring.keyframes[0].ts_ms;
        let first_audio = ring.packets.iter().filter(|p| p.kind == PacketKind::Audio).map(|p| p.ts_ms).find(|ts| *ts >= start);
        assert_eq!(first_audio, Some(start), "el audio empieza con la imagen");
    }

    #[test]
    fn memory_is_capped() {
        let ring = filled(1000, 60_000, 20_000);
        assert_consistent(&ring);
        assert!(ring.bytes <= 20_000, "{} bytes", ring.bytes);
        assert!(ring.span_ms() > 1_000);
    }

    #[test]
    fn a_dropped_codec_change_becomes_the_starting_header() {
        let mut ring = Ring::default();
        let header = |level: u8| flv::video_sequence_header_track(&[1, 0x64, 0, level, 0xff], false, 0);
        ring.push(&header(0x1f), 1_000, usize::MAX);
        for frame in 0..300 {
            if frame == 60 {
                ring.push(&header(0x28), 1_000, usize::MAX);
            }
            ring.push(&video(frame), 1_000, usize::MAX);
        }
        assert_consistent(&ring);
        assert_eq!(ring.headers.len(), 1);
        assert_eq!(ring.headers[0].data, header(0x28).data);
    }

    #[test]
    fn nothing_to_save_until_the_first_keyframe() {
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let buffer = ReplayBuffer::new(info, 30);
        buffer.push(&video(1));
        assert!(buffer.snapshot().is_none());
        buffer.push(&video(GOP));
        assert_eq!(buffer.snapshot().unwrap().packets.len(), 1);
    }
}
