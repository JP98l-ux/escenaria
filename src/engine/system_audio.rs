//! Audio del sistema: el loopback de la salida predeterminada o,
//! con la música separada (ver `engine::music`), dos capturas por proceso:
//! todo menos el programa de música (a `system`) y sólo él (a `music`).

use super::audio::AudioInput;
use super::devices::open_audio;
use super::music::MusicSplit;
use platform::wasapi::{self, AudioStream, ProcessAudio, Source};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Cada cuánto se comprueba la salida predeterminada y si el programa de
/// música se abrió o se cerró.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// Cada cuánto se mira si cambió el ajuste: separar o devolver la música
/// entra casi al momento.
const POLL: Duration = Duration::from_millis(100);

/// Captura en marcha; se para al soltarla.
pub struct SystemAudio {
    stop: Arc<AtomicBool>,
}

impl SystemAudio {
    pub fn start(system: Arc<AudioInput>, music: Arc<AudioInput>, split: Arc<MusicSplit>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        platform::process::spawn_detached("escenaria-system-audio", move || {
            let mut follower = Follower { system, music, capture: Capture::Closed, failed_pid: None };
            let mut checked: Option<(u64, Instant)> = None;
            while !stopped.load(Ordering::Relaxed) {
                let (generation, app) = split.current();
                if checked.is_none_or(|(seen, at)| seen != generation || at.elapsed() >= CHECK_EVERY) {
                    if checked.is_some_and(|(seen, _)| seen != generation) {
                        follower.failed_pid = None;
                    }
                    follower.refresh(app.as_deref());
                    checked = Some((generation, Instant::now()));
                }
                std::thread::sleep(POLL);
            }
        });
        Self { stop }
    }
}

impl Drop for SystemAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

enum Capture {
    Closed,
    /// Todo lo que suena por la salida predeterminada.
    Whole(AudioStream),
    /// La música (`pid`) por un lado y el resto por otro.
    Split { pid: u32, rest: AudioStream, music: AudioStream },
}

struct Follower {
    system: Arc<AudioInput>,
    music: Arc<AudioInput>,
    capture: Capture,
    /// Programa que no se pudo separar: no se reintenta hasta que cambie el
    /// ajuste (cada intento corta un momento el audio del sistema).
    failed_pid: Option<u32>,
}

impl Follower {
    /// Deja abierta la captura que toca para `app` (el programa de música, si se separa).
    fn refresh(&mut self, app: Option<&str>) {
        let pid = app.and_then(wasapi::find_app).filter(|pid| self.failed_pid != Some(*pid));
        let current = match (&self.capture, pid) {
            (Capture::Split { pid: open, rest, music }, Some(pid)) => *open == pid && rest.is_alive() && music.is_alive(),
            (Capture::Whole(stream), None) => is_default_output(stream),
            _ => false,
        };
        if current {
            return;
        }
        // Antes de abrir la nueva: dos capturas a la vez duplicarían el sonido.
        self.capture = Capture::Closed;
        if let Some(pid) = pid {
            match self.open_split(pid) {
                Some(split) => {
                    log::info!("Música separada: {} (pid {pid})", app.unwrap_or_default());
                    self.capture = split;
                    return;
                }
                None => {
                    log::warn!("No se pudo separar la música; se capta todo el audio del sistema");
                    self.failed_pid = Some(pid);
                }
            }
        }
        // Lo que quedase de la música no debe sonar tras devolverla a la mezcla del sistema.
        self.music.clear();
        if wasapi::default_output_id().is_some()
            && let Some(stream) = open_audio(Source::SystemOutput, self.system.clone())
        {
            self.capture = Capture::Whole(stream);
        }
    }

    fn open_split(&self, pid: u32) -> Option<Capture> {
        let rest = open_audio(Source::App { pid, audio: ProcessAudio::AllBut }, self.system.clone())?;
        let music = open_audio(Source::App { pid, audio: ProcessAudio::Only }, self.music.clone())?;
        Some(Capture::Split { pid, rest, music })
    }
}

/// El loopback captura un dispositivo concreto: si cambia la salida
/// predeterminada (auriculares, HDMI…) o se corta, hay que reabrirlo.
fn is_default_output(stream: &AudioStream) -> bool {
    stream.is_alive() && wasapi::default_output_id().as_deref() == Some(stream.device_id())
}
