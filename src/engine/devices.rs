//! Captura: pantallas y ventanas con Windows.Graphics.Capture,
//! micrófonos y audio del sistema con WASAPI, cámaras con Media Foundation.

use crate::config::VideoSettings;
use crate::engine::audio::{AudioInput, SAMPLE_RATE};
use crate::engine::capture::{DisplayRef, FrameSlot, WindowRef};
use platform::wasapi::{AudioStream, CHANNELS, Source};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Tras un fallo al abrir, cuánto se espera antes de reintentar.
const REOPEN_AFTER: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

pub fn list_shareable() -> ShareableContent {
    let displays = platform::cg::active_displays()
        .into_iter()
        .filter_map(|id| {
            let (width, height) = platform::cg::display_pixels(id)?;
            Some(DisplayInfo { id, uuid: platform::cg::display_uuid(id), width, height })
        })
        .collect();
    let windows = platform::screen::windows()
        .into_iter()
        .map(|w| WindowInfo { id: w.id, title: w.title, app: w.app, width: w.width, height: w.height })
        .collect();
    ShareableContent { displays, windows }
}

pub fn display_names() -> HashMap<u32, String> {
    platform::cg::active_displays()
        .into_iter()
        .filter_map(|id| Some((id, platform::screen::display_name(id)?)))
        .collect()
}

pub fn main_display_id() -> u32 {
    platform::screen::primary_display().unwrap_or_default()
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    platform::camera::cameras().into_iter().map(|camera| DeviceInfo { id: camera.id, name: camera.name }).collect()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::wasapi::microphones().into_iter().map(device_info).collect()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    platform::wasapi::default_microphone().map(device_info)
}

fn device_info(endpoint: platform::wasapi::Endpoint) -> DeviceInfo {
    DeviceInfo { id: endpoint.id, name: endpoint.name }
}

/// Nombre legible a partir del identificador de un micrófono o una cámara conectados.
pub fn name_from_unique_id(id: &str) -> Option<String> {
    platform::wasapi::microphones()
        .into_iter()
        .find(|mic| mic.id == id)
        .map(|mic| mic.name)
        .or_else(|| platform::camera::cameras().into_iter().find(|camera| camera.id == id).map(|camera| camera.name))
}

/// Abre `source` y vuelca sus muestras en `input`. `None` si no se pudo.
pub(super) fn open_audio(source: Source, input: Arc<AudioInput>) -> Option<AudioStream> {
    let what = format!("{source:?}");
    AudioStream::start(source, SAMPLE_RATE, move |samples| input.push_interleaved(samples, CHANNELS, None))
        .inspect_err(|e| log::warn!("No se pudo abrir el audio {what}: {e}"))
        .ok()
}

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: DisplayRef, cursor: bool },
    Window(WindowRef),
}

pub struct ScreenCapture {
    /// Avisa al hilo que mantiene la captura abierta de si está en espera; al
    /// soltarlo, el hilo la cierra.
    control: mpsc::Sender<bool>,
    standby: AtomicBool,
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        // El audio del sistema va aparte (`engine::system_audio`).
        _audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let (control, commands) = mpsc::channel();
        match (target, slot) {
            (ScreenTarget::Display { display, cursor }, Some(slot)) => {
                keep_capturing(VideoTarget::Display(display), cursor, video.fps, slot, commands)
            }
            (ScreenTarget::Window(window), Some(slot)) => {
                keep_capturing(VideoTarget::Window(window), false, video.fps, slot, commands)
            }
            (target, ..) => log::warn!("Captura sin destino: {target:?}"),
        }
        Self { control, standby: AtomicBool::new(false) }
    }

    #[cfg(test)]
    pub fn is_standby(&self) -> bool {
        self.standby.load(Ordering::Relaxed)
    }

    /// En espera (abierta sin verse) entrega sólo unos pocos frames por segundo.
    pub fn set_standby(&self, standby: bool) {
        if self.standby.swap(standby, Ordering::Relaxed) != standby {
            let _ = self.control.send(standby);
        }
    }
}

enum VideoTarget {
    Display(DisplayRef),
    Window(WindowRef),
}

impl VideoTarget {
    /// Destino de WGC ahora mismo: la pantalla se busca por su UUID cada vez
    /// (su id puede cambiar al reconectarla) y la ventana se comprueba (Windows
    /// reutiliza sus ids).
    fn resolve(&self) -> Option<platform::screen::Target> {
        match self {
            VideoTarget::Display(display) => display
                .resolve(platform::cg::active_displays(), platform::cg::display_uuid)
                .map(platform::screen::Target::Display),
            VideoTarget::Window(window) => window
                .resolve(platform::screen::window_identity, || {
                    platform::screen::windows().into_iter().map(|w| (w.id, w.app, w.title)).collect()
                })
                .map(platform::screen::Target::Window),
        }
    }
}

/// Abre la captura y la reabre si se corta (p. ej. al reconectar la pantalla)
/// hasta que se suelte. Una ventana reabierta tiene otro HWND: vuelve si se
/// reconoce por su app y su título.
fn keep_capturing(target: VideoTarget, cursor: bool, fps: u32, slot: Arc<FrameSlot>, commands: mpsc::Receiver<bool>) {
    platform::process::spawn_detached("escenaria-screen-capture", move || {
        let options = platform::screen::Options { cursor, max_fps: fps };
        let mut stream: Option<platform::screen::ScreenStream> = None;
        let mut warned = false;
        let mut standby = false;
        loop {
            if stream.as_ref().is_none_or(|s| !s.is_alive()) {
                drop(stream.take());
                let slot = slot.clone();
                let opened = target
                    .resolve()
                    .ok_or_else(|| "origen no disponible".to_string())
                    .and_then(|t| platform::screen::ScreenStream::start(t, options, move |frame| slot.publish(frame)));
                match opened {
                    Ok(opened) => {
                        opened.set_standby(standby);
                        stream = Some(opened);
                        warned = false;
                    }
                    Err(e) if !warned => {
                        log::warn!("No se pudo abrir la captura de pantalla: {e}; se reintentará");
                        warned = true;
                    }
                    Err(_) => {}
                }
            }
            match commands.recv_timeout(REOPEN_AFTER) {
                Ok(wanted) => {
                    standby = wanted;
                    if let Some(stream) = &stream {
                        stream.set_standby(standby);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
}

/// Tiempo seguido sin nadie que use los frames tras el que se cierra la cámara
/// (y se apaga su piloto). Al volver a usarse se reabre sola.
const CAMERA_IDLE_STOP: Duration = Duration::from_secs(30);
/// Cada cuánto el hilo de la cámara mira si alguien la usa.
const CAMERA_POLL: Duration = Duration::from_millis(100);

pub struct AvCapture {
    video: bool,
    /// Micrófono pedido; `None` = predeterminado del sistema.
    wanted: Option<String>,
    stream: Option<AudioStream>,
    opened_at: Instant,
    /// Para el hilo de la cámara al soltar la captura.
    camera_stop: Option<Arc<AtomicBool>>,
}

impl AvCapture {
    /// `canvas` es (lado corto del lienzo, fps). El hilo de la cámara la reabre
    /// si se desconecta y la cierra mientras nadie use sus frames (`active`).
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas: (u32, u32), active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let options = platform::camera::Options { canvas_height: canvas.0, fps: canvas.1 };
        keep_camera(device_id.to_string(), options, slot, active, stop.clone());
        Self {
            video: true,
            wanted: Some(device_id.to_string()),
            stream: None,
            opened_at: Instant::now(),
            camera_stop: Some(stop),
        }
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let wanted = device_id.map(str::to_string).filter(|id| !id.is_empty());
        let stream = open_audio(Source::Microphone(wanted.clone()), input);
        Self { video: false, wanted, stream, opened_at: Instant::now(), camera_stop: None }
    }

    /// Si hay que reabrirlo: se cortó, falló al abrir y ya hay a qué
    /// reintentar, o está abierto otro distinto del que toca (el pedido que
    /// ha vuelto o, con `follow_default`, el nuevo predeterminado).
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        if self.video {
            return false;
        }
        let target = self.target_microphone();
        let Some(stream) = &self.stream else {
            return self.opened_at.elapsed() >= REOPEN_AFTER && target.is_some();
        };
        if !stream.is_alive() {
            return true;
        }
        let switch = target.is_some_and(|id| id != stream.device_id());
        switch && (self.wanted.is_some() || follow_default)
    }

    /// El micrófono pedido si está conectado; si no, el predeterminado.
    fn target_microphone(&self) -> Option<String> {
        let wanted = self.wanted.as_ref().filter(|id| platform::wasapi::microphones().iter().any(|mic| &mic.id == *id));
        wanted.cloned().or_else(|| platform::wasapi::default_microphone().map(|mic| mic.id))
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

impl Drop for AvCapture {
    fn drop(&mut self) {
        if let Some(stop) = &self.camera_stop {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Mantiene la cámara abierta mientras se use y la reabre si se corta.
fn keep_camera(
    id: String,
    options: platform::camera::Options,
    slot: Arc<FrameSlot>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    platform::process::spawn_detached("escenaria-camera-keeper", move || {
        let mut stream: Option<platform::camera::CameraStream> = None;
        let mut retry_at = Instant::now();
        let mut idle_since: Option<Instant> = None;
        let mut warned = false;
        while !stop.load(Ordering::Relaxed) {
            let in_use = active.load(Ordering::Relaxed);
            let idle = !in_use && idle_since.get_or_insert_with(Instant::now).elapsed() >= CAMERA_IDLE_STOP;
            if in_use {
                idle_since = None;
            }
            if idle && stream.take().is_some() {
                log::info!("Cámara detenida: nadie usa sus frames");
            }
            let closed = stream.as_ref().is_none_or(|s| !s.is_alive());
            if !idle && closed && Instant::now() >= retry_at {
                drop(stream.take());
                let slot = slot.clone();
                match platform::camera::CameraStream::start(&id, options, move |frame| slot.publish(frame)) {
                    Ok(opened) => {
                        stream = Some(opened);
                        warned = false;
                    }
                    Err(e) => {
                        if !warned {
                            log::warn!("No se pudo abrir la cámara: {e}; se reintentará");
                            warned = true;
                        }
                        retry_at = Instant::now() + REOPEN_AFTER;
                    }
                }
            }
            std::thread::sleep(CAMERA_POLL);
        }
    });
}
