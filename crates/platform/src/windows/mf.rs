//! Codificador H.264 / HEVC de Media Foundation (MFT por hardware: NVENC,
//! Quick Sync o AMF; o uno de software si Windows lo trae).
//!
//! Cada codificador vive en su propio hilo (COM MTA), que es el único que toca
//! el MFT. Los MFT por hardware son asíncronos: piden cada frame
//! (`METransformNeedInput`) y avisan de cada salida (`METransformHaveOutput`).
//! Otro hilo espera esos eventos y los pasa al del codificador por el mismo
//! canal que los frames, así ninguno de los dos sondea.
//!
//! La salida es Annex B tal cual la entrega el MFT; la cabecera de secuencia
//! (VPS/SPS/PPS) acompaña a cada keyframe por si el codificador no la repite.
//!
//! Los frames que llegan en una textura de la GPU van al MFT sin pasar por la
//! CPU cuando se puede (`mf_input`).

use super::com::Com;
use super::cv::PixelBuffer;
use super::mf_input::{self, GpuInput};
use super::nv12;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};
use windows::core::{GUID, HRESULT, Interface, PWSTR};

/// Si el compositor debe dar sus frames en la GPU (no se pidió la vía por la
/// CPU con `ESCENARIA_ENCODE_CPU`). El codificador los acepta de las dos formas.
pub fn gpu_frames_enabled() -> bool {
    mf_input::enabled()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    fn subtype(self) -> GUID {
        match self {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub codec: Codec,
    /// Tamaño codificado (lados pares). Los frames que llegan (NV12) se
    /// escalan en la CPU si miden otra cosa: los MFT no escalan.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Bitrate constante; si no, medio con picos limitados.
    pub constant_bitrate: bool,
    /// Calidad constante (0.0..=1.0): reemplaza el control por bitrate si el codificador la acepta.
    pub quality: Option<f32>,
    /// Perfil H.264 (HEVC siempre usa Main, 4:2:0 de 8 bits).
    pub profile: Profile,
    /// El codificador sólo pone un keyframe por su cuenta tras tantos frames
    /// sin ninguno: los normales los pide quien llama a `encode`.
    pub max_keyframe_interval: u32,
    /// Directo: sin colas internas del codificador.
    pub low_latency: bool,
    /// Probar primero los MFT por hardware.
    pub prefer_hardware: bool,
}

/// Un frame codificado (Annex B).
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub pts_ms: i64,
    /// Conjuntos de parámetros del tipo de salida (Annex B), sólo en keyframes y si el MFT los da.
    pub sequence_header: Option<Arc<[u8]>>,
}

pub enum Output {
    Frame(EncodedFrame),
    /// El MFT rechazó un frame.
    Dropped,
    /// El codificador ya no funciona; no entregará nada más.
    Failed(String),
}

pub type OutputSink = Box<dyn FnMut(Output) + Send>;

/// Frames que pueden esperar al codificador antes de rechazar los nuevos (son
/// referencias, no copias): absorbe ráfagas tras un tirón del compositor.
const MAX_QUEUED: usize = 8;
/// Frames seguidos rechazados por el MFT tras los que se da por perdido.
const MAX_REJECTED: u32 = 30;
/// Espera máxima a que el hilo del codificador conteste.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Espera máxima a que el MFT entregue lo que retiene al cerrarse.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Unidades de 100 ns por milisegundo (tiempos de Media Foundation).
const HNS_PER_MS: i64 = 10_000;

pub struct Encoder {
    tx: Sender<Message>,
    queued: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    hardware: bool,
    gpu_input: bool,
    name: String,
}

enum Message {
    Frame(Input),
    Event(Event),
    Bitrate(u32, SyncSender<bool>),
    Stop,
}

struct Input {
    frame: PixelBuffer,
    pts_ms: u64,
    duration_ms: u64,
    keyframe: bool,
}

enum Event {
    NeedInput,
    HaveOutput,
    DrainComplete,
    Failed(HRESULT),
}

impl Encoder {
    /// Abre el codificador. `sink` recibe la salida en el hilo del codificador.
    pub fn new(settings: Settings, sink: OutputSink) -> Result<Self, String> {
        validate(&settings)?;
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let queued = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let worker = {
            let (tx, queued, alive) = (tx.clone(), queued.clone(), alive.clone());
            std::thread::Builder::new()
                .name("escenaria-mf-video".into())
                .spawn(move || run(settings, ready_tx, rx, tx, queued, alive, sink))
                .map_err(|e| format!("no se pudo lanzar el hilo del codificador: {e}"))?
        };
        match ready_rx.recv() {
            Ok(Ok((hardware, gpu_input, name))) => Ok(Self { tx, queued, alive, worker: Some(worker), hardware, gpu_input, name }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                Err("el hilo del codificador terminó sin abrirlo".into())
            }
        }
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// Los frames de la GPU del tamaño codificado llegan al MFT sin pasar por la CPU.
    pub fn takes_gpu_frames(&self) -> bool {
        self.gpu_input
    }

    /// Nombre del MFT (p. ej. «NVIDIA H.264 Encoder MFT»).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `false` si el codificador ya no funciona.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Encola un frame. `false` si se rechaza: la cola está llena (el
    /// codificador no da abasto) o el codificador ya no funciona.
    pub fn encode(&self, frame: PixelBuffer, pts_ms: u64, duration_ms: u64, keyframe: bool) -> bool {
        if !self.is_alive() {
            return false;
        }
        if self.queued.fetch_add(1, Ordering::AcqRel) >= MAX_QUEUED {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        let input = Input { frame, pts_ms, duration_ms, keyframe };
        if self.tx.send(Message::Frame(input)).is_err() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    /// Cambia el bitrate medio sin reiniciar el codificador.
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if !self.is_alive() || self.tx.send(Message::Bitrate(kbps, reply_tx)).is_err() {
            return false;
        }
        reply_rx.recv_timeout(REPLY_TIMEOUT).unwrap_or(false)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn validate(s: &Settings) -> Result<(), String> {
    let even = |v: u32| v > 0 && v.is_multiple_of(2);
    if !(even(s.width) && even(s.height)) {
        return Err(format!(
            "tamaño no válido para {}: {}×{}",
            s.codec.label(),
            s.width, s.height
        ));
    }
    if s.fps == 0 {
        return Err("frecuencia de frames nula".into());
    }
    Ok(())
}

/// Cuerpo del hilo del codificador.
fn run(
    settings: Settings,
    ready: SyncSender<Result<(bool, bool, String), String>>,
    rx: Receiver<Message>,
    tx: Sender<Message>,
    queued: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
    mut sink: OutputSink,
) {
    let _com = Com::init();
    let Some(_runtime) = Runtime::start() else {
        let _ = ready.send(Err("no se pudo iniciar Media Foundation".into()));
        return;
    };
    let mut session = match Session::open(&settings) {
        Ok(session) => session,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let pump = match session.start(tx) {
        Ok(pump) => pump,
        Err(e) => {
            let _ = ready.send(Err(format!("no se pudo arrancar {}: {e}", session.name)));
            return;
        }
    };
    let gpu_input = session.gpu.as_ref().is_some_and(GpuInput::feeds_transform);
    let _ = ready.send(Ok((session.hardware, gpu_input, session.name.clone())));
    if let Err(e) = session.serve(&rx, &queued, &mut sink) {
        log::warn!("Codificador {} perdido: {e}", session.name);
        alive.store(false, Ordering::Release);
        sink(Output::Failed(e));
    }
    alive.store(false, Ordering::Release);
    session.shutdown();
    if let Some(pump) = pump {
        let _ = pump.join();
    }
}

/// `MFStartup` mientras viva (es por proceso y lleva cuenta de referencias).
pub(crate) struct Runtime;

impl Runtime {
    pub(crate) fn start() -> Option<Self> {
        // SAFETY: sin punteros; se empareja con `MFShutdown` en `Drop`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.ok().map(|()| Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: empareja el `MFStartup` correcto de `start`.
        let _ = unsafe { MFShutdown() };
    }
}

/// Un MFT de codificación configurado.
struct Session {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    is_async: bool,
    hardware: bool,
    name: String,
    width: usize,
    height: usize,
    /// El MFT reserva sus propias muestras de salida.
    provides_samples: bool,
    output_size: u32,
    sequence_header: Option<Arc<[u8]>>,
    constant_bitrate: bool,
    rejected: u32,
    /// Dispositivo para frames de la GPU: se los da al MFT si éste lo acepta
    /// (`feeds_transform`) o, si no, los lee a la CPU. Se crea con el primero que llega.
    gpu: Option<GpuInput>,
}

impl Session {
    fn open(settings: &Settings) -> Result<Self, String> {
        let mut errors = Vec::new();
        let mut kinds = vec![false];
        if settings.prefer_hardware {
            kinds.insert(0, true);
        }
        for hardware in kinds {
            for activate in enumerate(hardware, settings.codec) {
                let name = friendly_name(&activate, settings.codec);
                // Con Direct3D primero (si es por hardware); si el MFT no se deja configurar así, sin él.
                let modes: &[bool] = if hardware && mf_input::enabled() { &[true, false] } else { &[false] };
                for &gpu in modes {
                    match Self::configure(&activate, settings, hardware, gpu, name.clone()) {
                        Ok(session) => return Ok(session),
                        Err(e) => {
                            log::info!("Media Foundation: {name} no sirve{}: {e}", if gpu { " con Direct3D" } else { "" });
                            errors.push(format!("{name}: {e}"));
                            // SAFETY: el objeto activado no se usa más (otro intento lo vuelve a crear).
                            let _ = unsafe { activate.ShutdownObject() };
                        }
                    }
                }
            }
        }
        if errors.is_empty() {
            return Err(format!("no hay ningún codificador {} de Media Foundation", settings.codec.label()));
        }
        Err(errors.join("; "))
    }

    fn configure(activate: &IMFActivate, s: &Settings, hardware: bool, use_gpu: bool, name: String) -> Result<Self, String> {
        // SAFETY: llamadas COM sobre interfaces válidas de este hilo; los
        // punteros apuntan a GUID y variables locales que viven durante cada llamada.
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().map_err(|e| e.to_string())?;
            let attributes = transform.GetAttributes().ok();
            let is_async = attributes.as_ref().and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok()) == Some(1);
            let d3d11_aware = attributes.as_ref().and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok()) == Some(1);
            if let Some(attributes) = &attributes {
                if is_async {
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| e.to_string())?;
                }
                if s.low_latency {
                    let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
                }
            }
            // Tras desbloquearlo (uno asíncrono no acepta nada antes) y antes de fijar los tipos.
            let mut gpu = None;
            if use_gpu {
                if !d3d11_aware {
                    return Err("no acepta Direct3D 11".into());
                }
                let input = GpuInput::new().ok_or("sin dispositivo Direct3D 11")?;
                if !input.attach(&transform) {
                    return Err("rechaza el dispositivo Direct3D 11".into());
                }
                gpu = Some(input);
            }
            let codec = transform.cast::<ICodecAPI>().ok();
            let mut session = Self {
                transform,
                codec,
                is_async,
                hardware,
                name,
                width: s.width as usize,
                height: s.height as usize,
                provides_samples: false,
                output_size: 0,
                sequence_header: None,
                constant_bitrate: s.constant_bitrate,
                rejected: 0,
                gpu,
            };
            session.set_codec_values(s);
            // Los codificadores piden el tipo de salida antes que el de entrada.
            let output = media_type(s, true)?;
            session.transform.SetOutputType(0, &output, 0).map_err(|e| format!("tipo de salida: {e}"))?;
            let input = media_type(s, false)?;
            session.transform.SetInputType(0, &input, 0).map_err(|e| format!("tipo de entrada: {e}"))?;
            session.refresh_output()?;
            if let Some(gpu) = &mut session.gpu {
                if !gpu.prepare_samples(&input) {
                    return Err("sin muestras de Direct3D 11".into());
                }
                log::info!("Media Foundation: {} recibe los frames en la GPU", session.name);
            }
            Ok(session)
        }
    }

    /// Opciones del códec. Cada MFT acepta un subconjunto: lo que rechace se queda por defecto.
    fn set_codec_values(&self, s: &Settings) {
        let Some(codec) = &self.codec else { return };
        let quality = s.quality.filter(|_| {
            set_u32(codec, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32)
        });
        let quality = quality
            .is_some_and(|q| set_u32(codec, &CODECAPI_AVEncCommonQuality, (q.clamp(0.0, 1.0) * 100.0).round() as u32));
        if !quality {
            let mode = if s.constant_bitrate {
                eAVEncCommonRateControlMode_CBR
            } else {
                eAVEncCommonRateControlMode_PeakConstrainedVBR
            };
            set_u32(codec, &CODECAPI_AVEncCommonRateControlMode, mode.0 as u32);
            self.apply_bitrate(s.bitrate_kbps);
        }
        set_u32(codec, &CODECAPI_AVEncMPVGOPSize, s.max_keyframe_interval.max(1));
        // Sin frames B: el orden de decodificación es el de presentación.
        set_u32(codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        set_bool(codec, &CODECAPI_AVLowLatencyMode, s.low_latency);
        // 0 velocidad … 100 calidad: prioriza nitidez.
        set_u32(codec, &CODECAPI_AVEncCommonQualityVsSpeed, if s.low_latency { 70 } else { 100 });
    }

    fn apply_bitrate(&self, kbps: u32) -> bool {
        let Some(codec) = &self.codec else { return false };
        let bps = kbps.clamp(100, 500_000).saturating_mul(1000);
        let ok = set_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, bps);
        if !self.constant_bitrate {
            // Picos de hasta 1,5× y un segundo de búfer.
            set_u32(codec, &CODECAPI_AVEncCommonMaxBitRate, bps.saturating_add(bps / 2));
        }
        set_u32(codec, &CODECAPI_AVEncCommonBufferSize, bps);
        ok
    }

    /// Relee lo que depende del tipo de salida vigente.
    fn refresh_output(&mut self) -> Result<(), String> {
        // SAFETY: llamadas COM sobre el MFT de este hilo; `GetBlob` escribe en un búfer del tamaño pedido.
        unsafe {
            let info = self.transform.GetOutputStreamInfo(0).map_err(|e| format!("salida: {e}"))?;
            self.provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            self.output_size = info.cbSize.max(nv12::frame_len(self.width, self.height) as u32);
            self.sequence_header = self.transform.GetOutputCurrentType(0).ok().and_then(|t| {
                let len = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
                let mut blob = vec![0; len as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).ok()?;
                Some(blob.into())
            });
        }
        Ok(())
    }

    /// Arranca el flujo; en un MFT asíncrono, también el hilo de sus eventos.
    fn start(&self, tx: Sender<Message>) -> windows::core::Result<Option<JoinHandle<()>>> {
        // SAFETY: mensajes sin parámetros al MFT de este hilo.
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        if !self.is_async {
            return Ok(None);
        }
        let events = EventSource(self.transform.cast::<IMFMediaEventGenerator>()?);
        let pump = std::thread::Builder::new()
            .name("escenaria-mf-events".into())
            .spawn(move || pump_events(events, tx))
            .map_err(|e| windows::core::Error::new(HRESULT(-1), e.to_string()))?;
        Ok(Some(pump))
    }

    /// Atiende frames, eventos y peticiones hasta `Stop`; entonces entrega lo
    /// que queda y vacía el MFT (los últimos frames de una grabación). `Err`
    /// si el MFT se pierde.
    fn serve(&mut self, rx: &Receiver<Message>, queued: &AtomicUsize, sink: &mut OutputSink) -> Result<(), String> {
        let mut credits = 0usize;
        let mut pending = VecDeque::new();
        let mut stop_at: Option<Instant> = None;
        let mut draining = false;
        loop {
            let message = match stop_at {
                None => rx.recv().ok(),
                Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok(),
            };
            // Sin remitentes o sin tiempo para vaciar: lo pendiente se pierde.
            let Some(message) = message else { return Ok(()) };
            match message {
                Message::Frame(input) => pending.push_back(input),
                Message::Event(Event::NeedInput) => credits += 1,
                Message::Event(Event::HaveOutput) => self.drain(sink)?,
                Message::Event(Event::DrainComplete) => return Ok(()),
                Message::Event(Event::Failed(status)) => return Err(format!("evento de error {status}")),
                Message::Bitrate(kbps, reply) => {
                    let _ = reply.send(self.apply_bitrate(kbps));
                }
                Message::Stop => stop_at = Some(Instant::now() + DRAIN_TIMEOUT),
            }
            while (!self.is_async || credits > 0)
                && let Some(input) = pending.pop_front()
            {
                queued.fetch_sub(1, Ordering::AcqRel);
                credits = credits.saturating_sub(1);
                self.feed(&input, sink)?;
                if !self.is_async {
                    self.drain(sink)?;
                }
            }
            if stop_at.is_some() && pending.is_empty() && !draining {
                draining = true;
                // SAFETY: mensaje sin parámetros al MFT de este hilo.
                if unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.is_err() {
                    return Ok(());
                }
                if !self.is_async {
                    // Un MFT síncrono entrega todo lo que retenía en cuanto se le pide.
                    return self.drain(sink);
                }
            }
        }
    }

    /// Entrega un frame al MFT. Un rechazo suelto sólo pierde ese frame.
    fn feed(&mut self, input: &Input, sink: &mut OutputSink) -> Result<(), String> {
        match self.submit(input) {
            Ok(()) => self.rejected = 0,
            Err(e) => {
                sink(Output::Dropped);
                self.rejected += 1;
                if self.rejected >= MAX_REJECTED {
                    return Err(format!("{} frames seguidos rechazados ({e})", self.rejected));
                }
            }
        }
        Ok(())
    }

    fn submit(&mut self, input: &Input) -> windows::core::Result<()> {
        let sample = match self.gpu_sample(&input.frame) {
            Some(sample) => sample,
            None => self.cpu_sample(&input.frame)?,
        };
        // SAFETY: la muestra y el MFT son de este hilo.
        unsafe {
            sample.SetSampleTime(input.pts_ms as i64 * HNS_PER_MS)?;
            sample.SetSampleDuration(input.duration_ms.max(1) as i64 * HNS_PER_MS)?;
            if input.keyframe
                && let Some(codec) = &self.codec
            {
                set_u32(codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    /// Muestra en la GPU, sin pasar por la CPU, si el frame está en una textura
    /// del tamaño codificado y el MFT recibe muestras de GPU.
    fn gpu_sample(&mut self, frame: &PixelBuffer) -> Option<IMFSample> {
        frame.gpu_surface()?;
        if (frame.width(), frame.height()) != (self.width, self.height) {
            return None;
        }
        self.gpu.as_mut().filter(|gpu| gpu.feeds_transform())?.sample(frame)
    }

    /// Muestra en memoria con el frame en NV12 contiguo (escalado si hace falta).
    fn cpu_sample(&mut self, frame: &PixelBuffer) -> windows::core::Result<IMFSample> {
        let read;
        let frame = match frame.gpu_surface() {
            Some(_) => {
                if self.gpu.is_none() {
                    self.gpu = GpuInput::new();
                }
                read = self.gpu.as_mut().and_then(|gpu| gpu.read(frame));
                read.as_ref().ok_or_else(|| windows::core::Error::new(MF_E_INVALIDMEDIATYPE, "no se pudo leer el frame de la GPU"))?
            }
            None => frame,
        };
        let len = nv12::frame_len(self.width, self.height);
        // SAFETY: el búfer mide `len` bytes y sólo se escribe entre `Lock` y
        // `Unlock`; la muestra es de este hilo.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            let written = !data.is_null() && nv12::write(frame, std::slice::from_raw_parts_mut(data, len), self.width, self.height);
            buffer.Unlock()?;
            if !written {
                return Err(windows::core::Error::new(MF_E_INVALIDMEDIATYPE, "el frame no es NV12 del tamaño esperado"));
            }
            buffer.SetCurrentLength(len as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            Ok(sample)
        }
    }

    /// Recoge todo lo que el MFT tenga listo.
    fn drain(&mut self, sink: &mut OutputSink) -> Result<(), String> {
        loop {
            match self.pull() {
                Ok(Some(frame)) => sink(Output::Frame(frame)),
                Ok(None) => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.renegotiate()?,
                Err(e) => return Err(format!("salida del codificador: {e}")),
            }
            if self.is_async {
                // Cada `METransformHaveOutput` anuncia una sola salida.
                return Ok(());
            }
        }
    }

    /// Una salida del MFT. `None` si no trajo muestra.
    fn pull(&self) -> windows::core::Result<Option<EncodedFrame>> {
        // SAFETY: `ProcessOutput` recibe un arreglo de una estructura válida;
        // las interfaces que deja en ella se recuperan con `ManuallyDrop::take`
        // para liberarlas una vez. Lectura del búfer entre `Lock` y `Unlock`.
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::take(&mut buffers[0].pSample);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));
            result?;
            let Some(sample) = sample else { return Ok(None) };
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let bytes = if data.is_null() { Vec::new() } else { std::slice::from_raw_parts(data, len as usize).to_vec() };
            buffer.Unlock()?;
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).is_ok_and(|v| v != 0);
            let pts_ms = sample.GetSampleTime().unwrap_or(0) / HNS_PER_MS;
            let sequence_header = keyframe.then(|| self.sequence_header.clone()).flatten();
            Ok(Some(EncodedFrame { data: bytes, keyframe, pts_ms, sequence_header }))
        }
    }

    /// El MFT cambió su formato de salida: se acepta el primero que ofrece.
    fn renegotiate(&mut self) -> Result<(), String> {
        // SAFETY: llamadas COM sobre el MFT de este hilo.
        unsafe {
            let available = self.transform.GetOutputAvailableType(0, 0).map_err(|e| e.to_string())?;
            self.transform.SetOutputType(0, &available, 0).map_err(|e| e.to_string())?;
        }
        self.refresh_output()
    }

    fn shutdown(&self) {
        // SAFETY: mensajes y apagado del MFT de este hilo. `Shutdown` despierta
        // al hilo de eventos (su `GetEvent` termina con `MF_E_SHUTDOWN`).
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

/// Generador de eventos de un MFT asíncrono.
struct EventSource(IMFMediaEventGenerator);

// SAFETY: los MFT asíncronos deben ser seguros entre hilos (modelo MTA de
// Media Foundation); de su generador sólo se llama a `GetEvent` desde otro hilo.
unsafe impl Send for EventSource {}

/// Pasa los eventos del MFT al hilo del codificador hasta que el MFT se apaga.
fn pump_events(events: EventSource, tx: Sender<Message>) {
    let _com = Com::init();
    loop {
        // SAFETY: llamada bloqueante sin punteros sobre una interfaz válida.
        let event = match unsafe { events.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            Ok(event) => event,
            Err(e) if e.code() == MF_E_SHUTDOWN => return,
            Err(e) => {
                let _ = tx.send(Message::Event(Event::Failed(e.code())));
                return;
            }
        };
        // SAFETY: lectura de propiedades del evento recibido.
        let (kind, status) = unsafe { (event.GetType().unwrap_or(0), event.GetStatus().unwrap_or(HRESULT(0))) };
        let kind = MF_EVENT_TYPE(kind as i32);
        let message = match () {
            _ if status.is_err() || kind == MEError => Event::Failed(status),
            _ if kind == METransformNeedInput => Event::NeedInput,
            _ if kind == METransformHaveOutput => Event::HaveOutput,
            _ if kind == METransformDrainComplete => Event::DrainComplete,
            _ => continue,
        };
        if tx.send(Message::Event(message)).is_err() {
            return;
        }
    }
}

/// MFT de codificación NV12 → `codec`, los mejores primero.
fn enumerate(hardware: bool, codec: Codec) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec.subtype() };
    let kind = if hardware { MFT_ENUM_FLAG_HARDWARE } else { MFT_ENUM_FLAG_SYNCMFT };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `MFTEnumEx` reserva `list` con `count` elementos; se toman todos
    // (el arreglo queda con `None`) y se libera con `CoTaskMemFree`.
    unsafe {
        let flags = kind | MFT_ENUM_FLAG_SORTANDFILTER;
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut count).is_err()
            || list.is_null()
        {
            return Vec::new();
        }
        let found = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
        CoTaskMemFree(Some(list as *const _));
        found
    }
}

fn friendly_name(activate: &IMFActivate, codec: Codec) -> String {
    let mut text = PWSTR::null();
    let mut len = 0;
    // SAFETY: `GetAllocatedString` reserva `text`, que se copia y se libera con `CoTaskMemFree`.
    unsafe {
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut len).is_err() || text.is_null() {
            return format!("MFT {}", codec.label());
        }
        let name = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0 as *const _));
        name
    }
}

/// Tipo de vídeo del tamaño codificado: el del códec a la salida (`output`), NV12 a la entrada.
fn media_type(s: &Settings, output: bool) -> Result<IMFMediaType, String> {
    let subtype = if output { s.codec.subtype() } else { MFVideoFormat_NV12 };
    let (width, height) = (s.width, s.height);
    // SAFETY: atributos de un tipo recién creado; los punteros son a GUID estáticos o locales.
    unsafe {
        let t = MFCreateMediaType().map_err(|e| e.to_string())?;
        let set = |r: windows::core::Result<()>| r.map_err(|e| e.to_string());
        set(t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video))?;
        set(t.SetGUID(&MF_MT_SUBTYPE, &subtype))?;
        set(t.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)))?;
        set(t.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1)))?;
        set(t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)))?;
        set(t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32))?;
        // El compositor produce NV12 BT.709 en rango vídeo.
        let _ = t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        if output {
            set(t.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate_kbps.clamp(100, 500_000) * 1000))?;
            let profile = match (s.codec, s.profile) {
                (Codec::Hevc, _) => eAVEncH265VProfile_Main_420_8.0,
                (Codec::H264, Profile::Baseline) => eAVEncH264VProfile_Base.0,
                (Codec::H264, Profile::Main) => eAVEncH264VProfile_Main.0,
                (Codec::H264, Profile::High) => eAVEncH264VProfile_High.0,
            };
            set(t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32))?;
        }
        Ok(t)
    }
}

/// Dos `u32` en un atributo `UINT64` (tamaños y fracciones de Media Foundation).
fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn set_u32(codec: &ICodecAPI, api: &GUID, value: u32) -> bool {
    let variant = variant(VT_UI4, VARIANT_0_0_0 { ulVal: value });
    // SAFETY: `VARIANT` local de tipo entero, válido durante la llamada.
    unsafe { codec.SetValue(api, &variant) }.is_ok()
}

fn set_bool(codec: &ICodecAPI, api: &GUID, value: bool) -> bool {
    let variant = variant(VT_BOOL, VARIANT_0_0_0 { boolVal: VARIANT_BOOL(if value { -1 } else { 0 }) });
    // SAFETY: `VARIANT` local de tipo booleano, válido durante la llamada.
    unsafe { codec.SetValue(api, &variant) }.is_ok()
}

/// `VARIANT` de un tipo simple (sin recursos que liberar).
fn variant(vt: windows::Win32::System::Variant::VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: value,
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{BufferPool, ColorMatrix, format};

    fn settings(codec: Codec, width: u32, height: u32, prefer_hardware: bool) -> Settings {
        Settings {
            codec,
            width,
            height,
            fps: 30,
            bitrate_kbps: 2000,
            constant_bitrate: true,
            quality: None,
            profile: Profile::High,
            max_keyframe_interval: 90,
            low_latency: true,
            prefer_hardware,
        }
    }

    /// Codifica `frames` frames grises y devuelve lo que salga.
    fn encode(settings: Settings, (width, height): (u32, u32), frames: u64) -> Result<(Vec<EncodedFrame>, bool), String> {
        let pool = BufferPool::new(width, height, format::NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        encode_with(settings, frames, |i| {
            let mut frame = pool.next_mut().unwrap();
            frame.lock().unwrap().plane_mut(0).unwrap().data.fill((i * 8) as u8);
            frame.into_shared()
        })
        .map(|(frames, hardware, _)| (frames, hardware))
    }

    /// Lo mismo con frames en texturas NV12 compartidas (como las del compositor).
    fn encode_gpu(settings: Settings, (width, height): (usize, usize), frames: u64) -> Result<(Vec<EncodedFrame>, bool, bool), String> {
        let device = crate::d3d11::Device::new(crate::d3d11::tests::SOLID).expect("dispositivo");
        // Como en el compositor: crece mientras el codificador retenga frames.
        let mut targets: Vec<crate::d3d11::SharedNv12> = Vec::new();
        encode_with(settings, frames, |i| {
            let free = match targets.iter().position(|t| t.is_free()) {
                Some(ix) => ix,
                None => {
                    targets.push(device.shared_nv12(width, height).expect("destino NV12"));
                    targets.len() - 1
                }
            };
            let target = &targets[free];
            let level = (i * 8 % 256) as f32 / 255.0;
            assert!(device.draw(&target.planes()[0], [level, 0.0, 0.0, 1.0], &[]));
            assert!(device.draw(&target.planes()[1], [0.5, 0.5, 0.0, 1.0], &[]));
            assert!(device.finish_shared());
            target.frame().unwrap()
        })
    }

    fn encode_with(settings: Settings, frames: u64, mut next: impl FnMut(u64) -> PixelBuffer) -> Result<(Vec<EncodedFrame>, bool, bool), String> {
        let (tx, rx) = mpsc::channel();
        let sink: OutputSink = Box::new(move |out| {
            if let Output::Frame(frame) = out {
                let _ = tx.send(frame);
            }
        });
        let encoder = Encoder::new(settings, sink)?;
        let mut out = Vec::new();
        for i in 0..frames {
            let frame = next(i);
            while !encoder.encode(frame.clone(), i * 33, 33, i == 0 || i == 20) {
                // Cola llena: el codificador va por detrás.
                std::thread::sleep(Duration::from_millis(5));
            }
            out.extend(rx.try_iter());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while out.len() < frames as usize - 2 && std::time::Instant::now() < deadline {
            out.extend(rx.recv_timeout(Duration::from_millis(100)).ok());
        }
        Ok((out, encoder.is_hardware(), encoder.takes_gpu_frames()))
    }

    fn assert_stream(frames: &[EncodedFrame], count: u64) {
        assert!(frames.len() as u64 >= count - 2, "salieron {} de {count} frames", frames.len());
        let first = &frames[0];
        assert!(first.keyframe, "el primer frame debe ser keyframe");
        assert!(first.data.starts_with(&[0, 0, 0, 1]) || first.data.starts_with(&[0, 0, 1]), "no es Annex B");
        assert!(frames.windows(2).all(|w| w[0].pts_ms <= w[1].pts_ms), "tiempos desordenados");
        assert!(frames.iter().any(|f| f.keyframe && f.pts_ms >= 20 * 33 - 1), "no respetó el keyframe pedido");
    }

    #[test]
    fn software_encoder_outputs_annex_b_with_requested_keyframes() {
        // Windows siempre trae el codificador H.264 de software.
        let (frames, hardware) = encode(settings(Codec::H264, 320, 240, false), (320, 240), 30).unwrap();
        assert!(!hardware);
        assert_stream(&frames, 30);
    }

    #[test]
    fn preferred_encoder_scales_input_and_encodes() {
        let (frames, hardware) = encode(settings(Codec::H264, 640, 360, true), (1280, 720), 30).unwrap();
        eprintln!("codificador por hardware: {hardware}");
        assert_stream(&frames, 30);
    }

    #[test]
    fn hevc_encoder_outputs_annex_b_when_available() {
        // HEVC necesita un MFT por hardware o las «Extensiones de vídeo HEVC».
        let (frames, hardware) = match encode(settings(Codec::Hevc, 640, 360, true), (640, 360), 30) {
            Ok(result) => result,
            Err(e) if e.starts_with("no hay ningún codificador") => return eprintln!("sin HEVC: {e}"),
            Err(e) => panic!("{e}"),
        };
        eprintln!("HEVC por hardware: {hardware}");
        assert_stream(&frames, 30);
    }

    #[test]
    fn encodes_gpu_frames_directly_scaled_and_in_software() {
        // Mismo tamaño: por la GPU si el MFT por hardware la acepta.
        let (frames, hardware, gpu) = encode_gpu(settings(Codec::H264, 640, 360, true), (640, 360), 30).unwrap();
        eprintln!("frames de GPU, codificador por hardware: {hardware}, entrada por GPU: {gpu}");
        assert!(gpu || !hardware || !mf_input::enabled(), "un MFT por hardware con Direct3D debería recibirlos en la GPU");
        assert_stream(&frames, 30);
        // Otro tamaño: se leen a la CPU y se escalan.
        let (frames, _, _) = encode_gpu(settings(Codec::H264, 320, 180, true), (640, 360), 30).unwrap();
        assert_stream(&frames, 30);
        // Codificador por software: siempre por la CPU.
        let (frames, hardware, gpu_input) = encode_gpu(settings(Codec::H264, 640, 360, false), (640, 360), 30).unwrap();
        assert!(!hardware && !gpu_input);
        assert_stream(&frames, 30);
    }

    #[test]
    fn rejects_odd_sizes() {
        let result = Encoder::new(settings(Codec::H264, 321, 240, false), Box::new(|_| {}));
        assert!(result.is_err());
    }
}
