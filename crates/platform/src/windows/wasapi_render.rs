//! Reproducción por la salida predeterminada (escucha del micrófono).
//!
//! Un hilo propio sondea cada `POLL` cuánto queda por sonar y pide a quien
//! la abrió muestras hasta tener `TARGET_LATENCY` en cola: poca latencia sin
//! cortes aunque el sondeo se retrase un poco.

use super::{BUFFER_HNS, CHANNELS, POLL, default_device, device_id, float_format};
use crate::windows::com::Com;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioRenderClient, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;

/// Audio en cola en el dispositivo: tres sondeos de margen.
const TARGET_LATENCY_MS: u32 = 30;

/// Reproducción en marcha; se para al soltarla.
pub struct AudioOutput {
    device_id: String,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOutput {
    /// Abre la salida predeterminada a `rate` Hz. `fill` recibe huecos de
    /// muestras `f32` estéreo intercaladas que debe rellenar por completo
    /// (con ceros si no tiene nada); se llama desde el hilo de reproducción.
    pub fn start(rate: u32, fill: impl FnMut(&mut [f32]) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (opened_tx, opened_rx) = mpsc::channel();
        let (stop2, alive2) = (stop.clone(), alive.clone());
        let thread = std::thread::Builder::new()
            .name("escenaria-wasapi-out".into())
            .spawn(move || {
                let _com = Com::init();
                let opened = match open(rate) {
                    Ok(opened) => opened,
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
                let _ = opened_tx.send(Ok(opened.device_id.clone()));
                if let Err(e) = run(&opened, rate, &stop2, fill) {
                    log::warn!("Reproducción de audio detenida: {e}");
                }
                alive2.store(false, Ordering::Relaxed);
            })
            .map_err(|e| format!("no se pudo crear el hilo de audio: {e}"))?;
        let mut this = Self { device_id: String::new(), stop, alive, thread: Some(thread) };
        match opened_rx.recv() {
            Ok(Ok(device_id)) => {
                this.device_id = device_id;
                Ok(this)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err("el hilo de audio terminó sin abrir la salida".into()),
        }
    }

    /// Identificador de la salida abierta.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// `false` si la reproducción se cortó (p. ej. se desconectó la salida).
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Opened {
    device_id: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    /// Tamaño del búfer del dispositivo en tramas.
    capacity: u32,
}

fn open(rate: u32) -> Result<Opened, String> {
    let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    let device = default_device(eRender).map_err(|e| fail("sin salida de audio", e))?;
    let device_id = device_id(&device).unwrap_or_default();
    // SAFETY: dispositivo válido; sin parámetros de activación.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| fail("no se pudo activar", e))?;
    let format = float_format(rate);
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: cliente recién activado; `format` vive durante la llamada.
    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &format, None) }
        .map_err(|e| fail("formato de audio rechazado", e))?;
    // SAFETY: cliente inicializado.
    let capacity = unsafe { client.GetBufferSize() }.map_err(|e| fail("sin tamaño de búfer", e))?;
    // SAFETY: cliente inicializado.
    let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(|e| fail("sin servicio de reproducción", e))?;
    Ok(Opened { device_id, client, render, capacity })
}

/// Tramas que faltan para tener `target` en cola, sin pasar del búfer.
fn frames_to_write(padding: u32, target: u32, capacity: u32) -> u32 {
    target.min(capacity).saturating_sub(padding)
}

/// Pide a `fill` `frames` tramas y las entrega al dispositivo.
fn write(opened: &Opened, frames: u32, fill: &mut impl FnMut(&mut [f32])) -> windows::core::Result<()> {
    // SAFETY: cliente arrancado o por arrancar; `frames` cabe en el hueco libre.
    let data = unsafe { opened.render.GetBuffer(frames)? };
    if data.is_null() {
        // SAFETY: devuelve el hueco obtenido (vacío) para no dejarlo reservado.
        return unsafe { opened.render.ReleaseBuffer(frames, 0) };
    }
    // SAFETY: WASAPI da `frames` tramas del formato pedido (f32 × CHANNELS,
    // alineado), escribibles en exclusiva hasta `ReleaseBuffer`.
    let samples = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), frames as usize * CHANNELS) };
    fill(samples);
    // SAFETY: entrega exactamente lo obtenido con `GetBuffer`.
    unsafe { opened.render.ReleaseBuffer(frames, 0) }
}

fn run(opened: &Opened, rate: u32, stop: &AtomicBool, mut fill: impl FnMut(&mut [f32])) -> windows::core::Result<()> {
    let target = rate * TARGET_LATENCY_MS / 1000;
    let result = (|| {
        // Se llena antes de arrancar: si no, lo primero que suena es un hueco.
        write(opened, frames_to_write(0, target, opened.capacity), &mut fill)?;
        // SAFETY: cliente inicializado.
        unsafe { opened.client.Start()? };
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(POLL);
            // SAFETY: cliente válido y arrancado.
            let padding = unsafe { opened.client.GetCurrentPadding()? };
            let frames = frames_to_write(padding, target, opened.capacity);
            if frames > 0 {
                write(opened, frames, &mut fill)?;
            }
        }
        Ok(())
    })();
    // SAFETY: pararlo sin arrancar, dos veces o tras un error es inocuo.
    let _ = unsafe { opened.client.Stop() };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn tops_up_to_the_target_without_overflowing() {
        assert_eq!(frames_to_write(0, 1440, 9600), 1440);
        assert_eq!(frames_to_write(1000, 1440, 9600), 440);
        assert_eq!(frames_to_write(2000, 1440, 9600), 0);
        assert_eq!(frames_to_write(0, 1440, 480), 480);
    }

    #[test]
    fn plays_silence_through_the_default_output() {
        let frames = Arc::new(AtomicUsize::new(0));
        let counted = frames.clone();
        let output = match AudioOutput::start(48_000, move |samples| {
            assert_eq!(samples.len() % CHANNELS, 0);
            samples.fill(0.0);
            counted.fetch_add(samples.len() / CHANNELS, Ordering::Relaxed);
        }) {
            Ok(output) => output,
            // Equipos sin salida de audio (CI): nada que probar.
            Err(e) => return eprintln!("sin salida de audio: {e}"),
        };
        assert!(!output.device_id().is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(output.is_alive());
        // 300 ms a 48 kHz: al menos lo que ha sonado más la cola inicial.
        assert!(frames.load(Ordering::Relaxed) >= 48_000 / 10);
        drop(output);
    }
}
