//! Audio del sistema, según `system_plan`:
//! - todo: el loopback de la salida predeterminada (a `system`);
//! - todo con la música separada (ver `engine::music`): dos capturas por
//!   proceso, todo menos el programa de música (a `system`) y sólo él (a `music`);
//! - sólo unos programas: una captura por proceso de cada uno (a `apps`). El
//!   que está cerrado no suena; nunca se vuelve a captar todo en su lugar.

use super::audio::{AppInputs, AudioInput};
use super::devices::open_audio;
use super::system_plan::{Plan, SystemPlan};
use platform::wasapi::{self, AppProcess, AudioStream, ProcessAudio, Source};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Cada cuánto se comprueba la salida predeterminada y si los programas se
/// abrieron o se cerraron.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// Cada cuánto se mira si cambió el ajuste: separar o devolver la música
/// entra casi al momento.
const POLL: Duration = Duration::from_millis(100);
/// Espera antes de reintentar un programa que Windows no dejó captar.
const APP_RETRY: Duration = Duration::from_secs(30);

/// Entradas del mezclador que llena la captura.
pub struct Inputs {
    pub system: Arc<AudioInput>,
    pub music: Arc<AudioInput>,
    pub apps: Arc<AppInputs>,
}

/// Captura en marcha; se para al soltarla.
pub struct SystemAudio {
    stop: Arc<AtomicBool>,
}

impl SystemAudio {
    pub fn start(inputs: Inputs, plan: Arc<SystemPlan>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        platform::process::spawn_detached("escenaria-system-audio", move || {
            let mut follower = Follower { inputs, capture: Capture::Closed, failed_pid: None, failed_apps: Vec::new() };
            let mut checked: Option<(u64, Instant)> = None;
            while !stopped.load(Ordering::Relaxed) {
                let generation = plan.generation();
                if checked.is_none_or(|(seen, at)| seen != generation || at.elapsed() >= CHECK_EVERY) {
                    if checked.is_some_and(|(seen, _)| seen != generation) {
                        follower.failed_pid = None;
                        follower.failed_apps.clear();
                    }
                    follower.refresh(&plan.current());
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

/// Captura de uno de los programas elegidos.
struct AppCapture {
    pid: u32,
    input: Arc<AudioInput>,
    stream: AudioStream,
}

enum Capture {
    Closed,
    /// Todo lo que suena por la salida predeterminada.
    Whole(AudioStream),
    /// La música (`pid`) por un lado y el resto por otro.
    Split { pid: u32, rest: AudioStream, music: AudioStream },
    /// Sólo los programas elegidos (y la música, si se separa) que estén abiertos.
    Apps(Vec<AppCapture>),
}

struct Follower {
    inputs: Inputs,
    capture: Capture,
    /// Programa que no se pudo separar: no se reintenta hasta que cambie el
    /// ajuste (cada intento corta un momento el audio del sistema).
    failed_pid: Option<u32>,
    /// Programas elegidos que no se pudieron captar y cuándo.
    failed_apps: Vec<(u32, Instant)>,
}

impl Follower {
    /// Deja abierta la captura que pide `plan`.
    fn refresh(&mut self, plan: &Plan) {
        match &plan.apps {
            Some(apps) => self.refresh_apps(apps, plan.music.as_deref()),
            None => self.refresh_system(plan.music.as_deref()),
        }
    }

    /// Todo el sistema, con el programa de música `app` aparte si se separa.
    fn refresh_system(&mut self, app: Option<&str>) {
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
        self.inputs.music.clear();
        if wasapi::default_output_id().is_some()
            && let Some(stream) = open_audio(Source::SystemOutput, self.inputs.system.clone())
        {
            self.capture = Capture::Whole(stream);
        }
    }

    fn open_split(&self, pid: u32) -> Option<Capture> {
        let rest = open_audio(Source::App { pid, audio: ProcessAudio::AllBut }, self.inputs.system.clone())?;
        let music = open_audio(Source::App { pid, audio: ProcessAudio::Only }, self.inputs.music.clone())?;
        Some(Capture::Split { pid, rest, music })
    }

    /// Sólo `apps` y, a su entrada, el programa de música. Los que siguen
    /// abiertos conservan su captura: añadir o quitar uno no corta los demás.
    fn refresh_apps(&mut self, apps: &[String], music: Option<&str>) {
        let mut open = match std::mem::replace(&mut self.capture, Capture::Closed) {
            Capture::Apps(open) => open,
            other => {
                drop(other);
                // Lo que quedase de todo el sistema no debe colarse.
                self.inputs.system.clear();
                self.inputs.music.clear();
                Vec::new()
            }
        };
        let targets: Vec<(&str, Arc<AudioInput>)> = music
            .map(|exe| (exe, self.inputs.music.clone()))
            .into_iter()
            .chain(apps.iter().filter_map(|exe| Some((exe.as_str(), self.inputs.apps.get(exe)?))))
            .collect();
        let wanted: Vec<(&str, Option<u32>)> = targets
            .iter()
            .map(|(exe, input)| (*exe, open.iter().find(|c| Arc::ptr_eq(&c.input, input)).map(|c| c.pid)))
            .collect();
        let Some(found) = wasapi::find_apps(&wanted) else {
            self.capture = Capture::Apps(open);
            return;
        };
        let pid_of = |input: &Arc<AudioInput>| {
            targets.iter().zip(&found).find_map(|((_, target), process)| match process {
                AppProcess::Open(pid) if Arc::ptr_eq(target, input) => Some(*pid),
                _ => None,
            })
        };
        open.retain(|capture| {
            let keep = capture.stream.is_alive() && pid_of(&capture.input) == Some(capture.pid);
            if !keep {
                capture.input.clear();
            }
            keep
        });
        self.failed_apps.retain(|(_, at)| at.elapsed() < APP_RETRY);
        for ((exe, input), process) in targets.iter().zip(&found) {
            let AppProcess::Open(pid) = *process else { continue };
            let known = open.iter().any(|c| Arc::ptr_eq(&c.input, input)) || self.failed_apps.iter().any(|(p, _)| *p == pid);
            if known {
                continue;
            }
            match open_audio(Source::App { pid, audio: ProcessAudio::Only }, input.clone()) {
                Some(stream) => {
                    log::info!("Audio de {exe} (pid {pid})");
                    open.push(AppCapture { pid, input: input.clone(), stream });
                }
                None => self.failed_apps.push((pid, Instant::now())),
            }
        }
        self.capture = Capture::Apps(open);
    }
}

/// El loopback captura un dispositivo concreto: si cambia la salida
/// predeterminada (auriculares, HDMI…) o se corta, hay que reabrirlo.
fn is_default_output(stream: &AudioStream) -> bool {
    stream.is_alive() && wasapi::default_output_id().as_deref() == Some(stream.device_id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audio::AppLevel;

    fn own_exe() -> String {
        std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn follows_only_the_chosen_apps_that_are_open() {
        let inputs = Inputs { system: Arc::default(), music: Arc::default(), apps: Arc::default() };
        let own = own_exe();
        let level = |exe| AppLevel { exe, volume: 1.0, muted: false };
        inputs.apps.set(&[level(&own), level("no-existe-7f3a.exe")]);
        let apps = inputs.apps.clone();
        let mut follower = Follower { inputs, capture: Capture::Closed, failed_pid: None, failed_apps: Vec::new() };
        let mut plan = Plan { music: None, apps: Some(vec![own.clone(), "no-existe-7f3a.exe".into()]) };
        follower.refresh(&plan);
        let captured = |follower: &Follower| match &follower.capture {
            Capture::Apps(open) => open.iter().map(|c| Arc::as_ptr(&c.input)).collect::<Vec<_>>(),
            _ => panic!("nunca se vuelve a captar todo el sistema"),
        };
        if !follower.failed_apps.is_empty() {
            return eprintln!("sin captura por proceso (CI)");
        }
        let first = captured(&follower);
        assert_eq!(first, [Arc::as_ptr(&apps.get(&own).unwrap())]);
        follower.refresh(&plan);
        assert_eq!(captured(&follower), first, "sin cambios sigue la misma captura");
        // Quitarlo y volverlo a poner crea otra entrada: la captura pasa a ella.
        apps.set(&[]);
        apps.set(&[level(&own)]);
        follower.refresh(&plan);
        assert_eq!(captured(&follower), [Arc::as_ptr(&apps.get(&own).unwrap())]);
        apps.set(&[]);
        plan.apps = Some(Vec::new());
        follower.refresh(&plan);
        assert!(captured(&follower).is_empty());
    }
}
