//! Escucha del micrófono: la voz ya procesada (supresión, puerta, cadena de
//! voz y volumen) suena por la salida predeterminada para ajustar los filtros.
//!
//! El mezclador deja bloques de 21 ms en `MonitorTap` y el hilo de la salida
//! los recoge a su ritmo. Sólo para ajustar, no para emitir: en Windows la
//! captura del audio del sistema recogería esta salida (ver `Engine`).

use super::audio::{BLOCK_FRAMES, SAMPLE_RATE};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const CHANNELS: usize = 2;

/// Hay salida de audio para la escucha en esta plataforma.
pub const SUPPORTED: bool = true;

/// Más de esto en cola es retraso acumulado (la salida va más lenta que el
/// mezclador): se descarta lo más antiguo.
const MAX_QUEUED: usize = BLOCK_FRAMES * 4;
/// Tras quedarse sin muestras, no se reanuda hasta tener un bloque: mejor un
/// hueco que una sucesión de chasquidos.
const RESUME_AT: usize = BLOCK_FRAMES;

/// Cola entre el mezclador y la salida. Inactiva no cuesta nada al mezclador.
#[derive(Default)]
pub struct MonitorTap {
    active: AtomicBool,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    samples: VecDeque<[f32; CHANNELS]>,
    /// Hay margen suficiente para ir sacando muestras.
    playing: bool,
}

impl MonitorTap {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    fn set_active(&self, on: bool) {
        let mut queue = self.queue.lock();
        queue.samples.clear();
        queue.playing = false;
        self.active.store(on, Ordering::Relaxed);
    }

    /// Desde el mezclador: añade lo que se va a mezclar del micrófono.
    pub fn push(&self, frames: impl Iterator<Item = [f32; CHANNELS]>) {
        if !self.is_active() {
            return;
        }
        let mut queue = self.queue.lock();
        queue.samples.extend(frames);
        let excess = queue.samples.len().saturating_sub(MAX_QUEUED);
        queue.samples.drain(..excess);
    }

    /// Desde la salida: rellena `out` (estéreo intercalado), con silencio si falta.
    pub fn pull(&self, out: &mut [f32]) {
        let (out, _) = out.as_chunks_mut::<CHANNELS>();
        let mut queue = self.queue.lock();
        if !queue.playing && queue.samples.len() >= RESUME_AT {
            queue.playing = true;
        }
        let available = if queue.playing { queue.samples.len().min(out.len()) } else { 0 };
        for (dst, src) in out.iter_mut().zip(queue.samples.drain(..available)) {
            *dst = src;
        }
        out[available..].fill([0.0; CHANNELS]);
        if available < out.len() {
            queue.playing = false;
        }
    }
}

/// Escucha en marcha: suena mientras viva.
pub struct Monitor {
    tap: Arc<MonitorTap>,
    _output: platform::wasapi::AudioOutput,
}

impl Monitor {
    pub fn start(tap: Arc<MonitorTap>) -> Result<Self, String> {
        Self::open(tap)
    }

    fn open(tap: Arc<MonitorTap>) -> Result<Self, String> {
        tap.set_active(true);
        let reader = tap.clone();
        match platform::wasapi::AudioOutput::start(SAMPLE_RATE, move |out| reader.pull(out)) {
            Ok(output) => Ok(Self { tap, _output: output }),
            Err(e) => {
                tap.set_active(false);
                Err(e)
            }
        }
    }

}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.tap.set_active(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(n: usize, value: f32) -> impl Iterator<Item = [f32; 2]> {
        std::iter::repeat_n([value, value], n)
    }

    #[test]
    fn inactive_tap_keeps_nothing() {
        let tap = MonitorTap::default();
        tap.push(frames(BLOCK_FRAMES, 0.5));
        let mut out = vec![1.0; 64];
        tap.pull(&mut out);
        assert!(out.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn waits_for_a_block_then_plays_and_refills_after_running_dry() {
        let tap = MonitorTap::default();
        tap.set_active(true);
        tap.push(frames(100, 0.5));
        let mut out = vec![1.0; 2 * 50];
        tap.pull(&mut out);
        assert!(out.iter().all(|&x| x == 0.0), "con menos de un bloque, silencio");

        tap.push(frames(BLOCK_FRAMES, 0.5));
        tap.pull(&mut out);
        assert!(out.iter().all(|&x| x == 0.5));

        // Se vacía: lo que falta sale en silencio y espera otro bloque.
        let mut big = vec![1.0; 2 * 2 * BLOCK_FRAMES];
        tap.pull(&mut big);
        assert_eq!(big.last(), Some(&0.0));
        tap.push(frames(10, 0.5));
        tap.pull(&mut out);
        assert!(out.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn drops_the_oldest_audio_when_the_output_falls_behind() {
        let tap = MonitorTap::default();
        tap.set_active(true);
        tap.push(frames(MAX_QUEUED, 0.1));
        tap.push(frames(BLOCK_FRAMES, 0.9));
        assert_eq!(tap.queue.lock().samples.len(), MAX_QUEUED);
        assert_eq!(tap.queue.lock().samples.back(), Some(&[0.9, 0.9]));
        tap.set_active(false);
        assert!(tap.queue.lock().samples.is_empty());
    }
}
