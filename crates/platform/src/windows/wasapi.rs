//! Audio con WASAPI: lista de micrófonos y captura (micrófono o, en modo
//! loopback, lo que suena por la salida predeterminada).
//!
//! La captura corre en un hilo propio (con COM en modo multihilo) que sondea
//! cada `POLL` el búfer del dispositivo: en loopback no hay eventos mientras
//! no suena nada, así que el sondeo sirve para los dos casos. WASAPI convierte
//! al formato pedido (`f32` estéreo intercalado a la frecuencia del motor).

use super::com::Com;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, EDataFlow,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture,
    eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ,
};
use windows::core::{HSTRING, PWSTR};

/// Canales que entrega la captura (intercalados).
pub const CHANNELS: usize = 2;
/// `WAVE_FORMAT_IEEE_FLOAT` (Multimedia; no merece la feature).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const BITS_PER_SAMPLE: u16 = 32;
/// Búfer del dispositivo: holgura de sobra para el sondeo.
const BUFFER_HNS: i64 = 2_000_000;
const POLL: Duration = Duration::from_millis(10);

#[path = "wasapi_render.rs"]
mod render;
pub use render::AudioOutput;
#[path = "wasapi_process.rs"]
mod process;
pub use process::{AppProcess, ProcessAudio, find_app, find_apps, is_running_elsewhere};
#[path = "wasapi_sessions.rs"]
mod sessions;
pub use sessions::apps_with_audio;

/// `f32` estéreo intercalado a `rate` Hz: el formato del motor (WASAPI convierte).
fn float_format(rate: u32) -> WAVEFORMATEX {
    let block_align = CHANNELS as u16 * BITS_PER_SAMPLE / 8;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    }
}

/// Dispositivo de audio: identificador de WASAPI y nombre visible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
}

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    // SAFETY: CLSID y contexto válidos; COM está inicializado en el hilo (ver `Com`).
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Micrófonos activos.
pub fn microphones() -> Vec<Endpoint> {
    let _com = Com::init();
    let list = || -> windows::core::Result<Vec<Endpoint>> {
        // SAFETY: enumerador válido; flujo y máscara constantes.
        let devices = unsafe { enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
        // SAFETY: colección válida.
        let count = unsafe { devices.GetCount()? };
        // SAFETY: índices dentro de `count`.
        Ok((0..count).filter_map(|i| unsafe { devices.Item(i) }.ok()).filter_map(|d| endpoint(&d)).collect())
    };
    list().unwrap_or_else(|e| {
        log::warn!("No se pudieron listar los micrófonos: {e}");
        Vec::new()
    })
}

/// Micrófono predeterminado del sistema.
pub fn default_microphone() -> Option<Endpoint> {
    let _com = Com::init();
    default_device(eCapture).ok().and_then(|device| endpoint(&device))
}

/// Identificador de la salida predeterminada (la que captura el loopback).
pub fn default_output_id() -> Option<String> {
    let _com = Com::init();
    default_device(eRender).ok().and_then(|device| device_id(&device))
}

fn default_device(flow: EDataFlow) -> windows::core::Result<IMMDevice> {
    // SAFETY: enumerador válido; flujo y rol constantes.
    unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole) }
}

fn endpoint(device: &IMMDevice) -> Option<Endpoint> {
    let id = device_id(device)?;
    let name = friendly_name(device).unwrap_or_else(|| id.clone());
    Some(Endpoint { id, name })
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: dispositivo válido; la cadena la reserva COM y se libera aquí.
    unsafe {
        let id = device.GetId().ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const _));
        text
    }
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: dispositivo y almacén válidos; el PROPVARIANT y la cadena se
    // liberan con sus funciones antes de salir.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let text: Option<PWSTR> = PropVariantToStringAlloc(&value).ok();
        let _ = PropVariantClear(&mut value);
        let text = text?;
        let name = text.to_string().ok();
        CoTaskMemFree(Some(text.0 as *const _));
        name.filter(|n| !n.is_empty())
    }
}

/// Qué se captura.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Un micrófono por identificador, o el predeterminado.
    Microphone(Option<String>),
    /// Lo que suena por la salida predeterminada.
    SystemOutput,
    /// Lo que suena por un programa (`pid`, ver `find_app`), o todo lo demás.
    App { pid: u32, audio: ProcessAudio },
}

/// Captura en marcha; se para al soltarla.
pub struct AudioStream {
    device_id: String,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioStream {
    /// Abre `source` y entrega a `on_data` bloques de muestras `f32` estéreo
    /// intercaladas a `rate` Hz (desde el hilo de captura).
    pub fn start(source: Source, rate: u32, on_data: impl FnMut(&[f32]) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (opened_tx, opened_rx) = mpsc::channel();
        let (stop2, alive2) = (stop.clone(), alive.clone());
        let thread = std::thread::Builder::new()
            .name("escenaria-wasapi".into())
            .spawn(move || {
                let _com = Com::init();
                let opened = match open(&source, rate) {
                    Ok(opened) => opened,
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
                let _ = opened_tx.send(Ok(opened.device_id.clone()));
                if let Err(e) = run(&opened, &stop2, on_data) {
                    log::warn!("Captura de audio detenida: {e}");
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
            Err(_) => Err("el hilo de audio terminó sin abrir el dispositivo".into()),
        }
    }

    /// Identificador del dispositivo abierto.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// `false` si la captura se cortó (p. ej. se desconectó el dispositivo).
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for AudioStream {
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
    capture: IAudioCaptureClient,
}

/// Identificador que devuelve `AudioStream::device_id` en la captura por
/// proceso (no va ligada a un dispositivo).
pub const APP_CAPTURE_ID: &str = "process-loopback";

/// Cliente de audio sin inicializar, su dispositivo y si es loopback.
fn activate(source: &Source) -> Result<(IAudioClient, String, bool), String> {
    let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    if let Source::App { pid, audio } = source {
        return Ok((process::activate(*pid, *audio)?, APP_CAPTURE_ID.to_string(), true));
    }
    let enumerator = enumerator().map_err(|e| fail("sin enumerador de audio", e))?;
    let (device, loopback) = match source {
        // SAFETY: enumerador válido; identificador terminado en NUL.
        Source::Microphone(Some(id)) => (unsafe { enumerator.GetDevice(&HSTRING::from(id.as_str())) }, false),
        // SAFETY: enumerador válido; flujo y rol constantes.
        Source::Microphone(None) => (unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }, false),
        // SAFETY: ídem.
        Source::SystemOutput | Source::App { .. } => (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }, true),
    };
    let device = device.map_err(|e| fail("dispositivo de audio no disponible", e))?;
    let device_id = device_id(&device).unwrap_or_default();
    // SAFETY: dispositivo válido; sin parámetros de activación.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| fail("no se pudo activar", e))?;
    Ok((client, device_id, loopback))
}

fn open(source: &Source, rate: u32) -> Result<Opened, String> {
    let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    let (client, device_id, loopback) = activate(source)?;
    let format = float_format(rate);
    let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    if loopback {
        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }
    // SAFETY: cliente recién activado; `format` vive durante la llamada.
    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &format, None) }
        .map_err(|e| fail("formato de audio rechazado", e))?;
    // SAFETY: cliente inicializado.
    let capture: IAudioCaptureClient = unsafe { client.GetService() }.map_err(|e| fail("sin servicio de captura", e))?;
    // SAFETY: cliente inicializado.
    unsafe { client.Start() }.map_err(|e| fail("no se pudo arrancar", e))?;
    Ok(Opened { device_id, client, capture })
}

fn run(opened: &Opened, stop: &AtomicBool, mut on_data: impl FnMut(&[f32])) -> windows::core::Result<()> {
    let mut silence = Vec::new();
    let result = (|| {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(POLL);
            // SAFETY: cliente de captura válido y arrancado.
            while unsafe { opened.capture.GetNextPacketSize()? } > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                // SAFETY: salidas locales; el búfer es válido hasta `ReleaseBuffer`.
                unsafe { opened.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
                let len = frames as usize * CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    silence.resize(len, 0.0);
                    on_data(&silence);
                } else {
                    // SAFETY: WASAPI entrega `frames` tramas del formato pedido
                    // (f32 × CHANNELS, alineado) válidas hasta `ReleaseBuffer`.
                    on_data(unsafe { std::slice::from_raw_parts(data.cast::<f32>(), len) });
                }
                // SAFETY: libera exactamente lo obtenido con `GetBuffer`.
                unsafe { opened.capture.ReleaseBuffer(frames)? };
            }
        }
        Ok(())
    })();
    // SAFETY: cliente arrancado; pararlo dos veces o tras un error es inocuo.
    let _ = unsafe { opened.client.Stop() };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn captures_what_the_system_plays() {
        let frames = Arc::new(AtomicUsize::new(0));
        let counted = frames.clone();
        let stream = match AudioStream::start(Source::SystemOutput, 48_000, move |samples| {
            assert_eq!(samples.len() % CHANNELS, 0);
            counted.fetch_add(samples.len() / CHANNELS, Ordering::Relaxed);
        }) {
            Ok(stream) => stream,
            // Equipos sin salida de audio (CI): nada que probar.
            Err(e) => return eprintln!("sin salida de audio: {e}"),
        };
        assert!(!stream.device_id().is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(stream.is_alive());
        drop(stream);
    }

    #[test]
    fn captures_everything_but_one_app() {
        let source = Source::App { pid: std::process::id(), audio: ProcessAudio::AllBut };
        let stream = match AudioStream::start(source, 48_000, |samples| assert_eq!(samples.len() % CHANNELS, 0)) {
            Ok(stream) => stream,
            // Windows anterior a 10 2004 o sin servicio de audio (CI).
            Err(e) => return eprintln!("sin captura por proceso: {e}"),
        };
        assert_eq!(stream.device_id(), APP_CAPTURE_ID);
        std::thread::sleep(Duration::from_millis(300));
        assert!(stream.is_alive());
    }

    #[test]
    fn lists_microphones_with_names() {
        for mic in microphones() {
            assert!(!mic.id.is_empty() && !mic.name.is_empty());
        }
    }
}
