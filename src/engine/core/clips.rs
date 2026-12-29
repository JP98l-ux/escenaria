//! Clips: engancha el búfer de los últimos segundos (`engine::replay`) a un
//! codificador y lo guarda cuando se pide.
//!
//! Para gastar lo mínimo se engancha a uno que ya esté trabajando (el directo
//! o, si no hay, la grabación). Sólo abre uno propio si ninguno sirve: con los
//! clips siempre activos o emitiendo únicamente con Enhanced Broadcasting.

use super::{Engine, Hub, Session, ix};
use crate::config::{Canvas, Config, OutputSettings};
use crate::engine::recorder;
use crate::engine::replay::ReplayBuffer;
use crate::i18n::tr;
use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct Shared {
    attached: Mutex<Option<Attached>>,
    /// Ajustes con los que no se pudo abrir un codificador: no se reintenta
    /// hasta que cambien.
    failed: Mutex<Option<EncodingKey>>,
    saving: Arc<AtomicBool>,
}

struct Attached {
    hub: Arc<Hub>,
    buffer: Arc<ReplayBuffer>,
    key: EncodingKey,
}

/// Ajustes que obligan a abrir otro codificador si cambian.
#[derive(Clone, PartialEq)]
struct EncodingKey {
    size: (u32, u32),
    fps: u32,
    video_kbps: u32,
    output: OutputSettings,
}

impl EncodingKey {
    fn of(config: &Config) -> Self {
        // La carpeta no afecta al codificador.
        let output = OutputSettings { record_dir: String::new(), ..config.output.clone() };
        let video = &config.video;
        Self { size: (video.width, video.height), fps: video.fps, video_kbps: config.stream_bitrate(Canvas::Main), output }
    }
}

/// Resultado de guardar un clip; llega cuando el archivo está completo.
pub type ClipResult = async_channel::Receiver<Result<PathBuf>>;

impl Hub {
    /// Sólo lo mantiene en marcha el búfer de clips.
    fn only_clips(&self) -> bool {
        self.broadcaster.read().is_none() && self.recorder.read().is_none()
    }
}

impl Session {
    /// Los repartos de los que se puede sacar un clip, por preferencia.
    fn clip_hubs(&self) -> impl Iterator<Item = (&Arc<Hub>, crate::engine::flv::StreamInfo)> {
        self.pipelines[ix(Canvas::Main)].iter().chain(&self.recording).map(|p| (&p.hub, p.info.stream_info()))
    }
}

impl Engine {
    /// Pone el búfer de clips al día con los ajustes y con lo que se emite o se
    /// graba. Se llama cada segundo: sin cambios no hace nada. Puede abrir un
    /// codificador, así que no debe llamarse desde el hilo de la interfaz.
    pub fn sync_clips(&self, config: &Config) -> Result<()> {
        let shared = &self.inner.clips;
        let mut attached = shared.attached.lock();
        let publishing = self.is_streaming() || self.is_recording();
        let clips = &config.clips;
        let wanted = self.inner.running.load(Ordering::Relaxed) && clips.enabled && (clips.always || publishing);
        let key = EncodingKey::of(config);
        if let Some(current) = attached.as_ref() {
            if wanted && self.still_fits(current, &key) {
                current.buffer.set_seconds(clips.seconds);
                return Ok(());
            }
            self.detach_clips(&mut attached);
        }
        if !wanted {
            *shared.failed.lock() = None;
            return Ok(());
        }
        if self.attach_clips(&mut attached, clips.seconds, &key) || shared.failed.lock().as_ref() == Some(&key) {
            return Ok(());
        }
        if let Err(e) = self.ensure_pipeline(Canvas::Main, config) {
            *shared.failed.lock() = Some(key);
            return Err(e);
        }
        log::info!("Clips: codificador propio en marcha");
        self.attach_clips(&mut attached, clips.seconds, &key);
        Ok(())
    }

    /// `false` si su codificador ya no existe, usa ajustes viejos o sólo sigue
    /// abierto por los clips cuando ya hay otro trabajando.
    fn still_fits(&self, current: &Attached, key: &EncodingKey) -> bool {
        let guard = self.inner.session.lock();
        let Some(session) = guard.as_ref() else { return false };
        if !session.clip_hubs().any(|(hub, _)| Arc::ptr_eq(hub, &current.hub)) {
            return false;
        }
        !current.hub.only_clips() || (current.key == *key && session.clip_hubs().all(|(hub, _)| hub.only_clips()))
    }

    /// Engancha el búfer a un codificador en marcha, si lo hay.
    fn attach_clips(&self, attached: &mut Option<Attached>, seconds: u32, key: &EncodingKey) -> bool {
        // Con la sesión tomada: nadie puede soltar el codificador entretanto.
        let guard = self.inner.session.lock();
        let Some((hub, info)) = guard.as_ref().and_then(|s| s.clip_hubs().next()) else { return false };
        let buffer = Arc::new(ReplayBuffer::new(info, seconds));
        *hub.replay.write() = Some(buffer.clone());
        hub.sync_headers();
        *attached = Some(Attached { hub: hub.clone(), buffer, key: key.clone() });
        true
    }

    fn detach_clips(&self, attached: &mut Option<Attached>) {
        if let Some(old) = attached.take() {
            *old.hub.replay.write() = None;
            self.end_idle_pipelines();
        }
    }

    /// Antes de emitir o grabar: si el codificador abierto sólo sirve a los
    /// clips y usa ajustes viejos, se suelta para que el directo use los suyos.
    pub(super) fn release_stale_clips(&self, config: &Config) {
        let key = EncodingKey::of(config);
        self.release_clips_if(|current| current.key != key);
    }

    /// Suelta el codificador si sólo sirve a los clips (cambia el tamaño del vídeo).
    pub(super) fn release_idle_clips(&self) {
        self.release_clips_if(|_| true);
    }

    fn release_clips_if(&self, stale: impl FnOnce(&Attached) -> bool) {
        let mut attached = self.inner.clips.attached.lock();
        if attached.as_ref().is_some_and(|current| current.hub.only_clips() && stale(current)) {
            self.detach_clips(&mut attached);
        }
    }

    pub(super) fn stop_clips(&self) {
        self.detach_clips(&mut self.inner.clips.attached.lock());
    }

    /// Segundos listos para guardar; `None` si los clips no están en marcha.
    pub fn clip_seconds(&self) -> Option<u32> {
        // Nunca espera: `sync_clips` puede estar abriendo un codificador.
        self.inner.clips.attached.try_lock()?.as_ref().map(|current| current.buffer.seconds())
    }

    /// Guarda los últimos segundos en `dir`, en otro hilo.
    pub fn save_clip(&self, dir: &str) -> Result<ClipResult> {
        let shared = &self.inner.clips;
        let buffer = shared.attached.try_lock().and_then(|attached| attached.as_ref().map(|current| current.buffer.clone()));
        let Some(buffer) = buffer else {
            bail!(tr("Los clips no están en marcha: empieza a emitir o a grabar", "Clips aren't running: start streaming or recording"));
        };
        let Some(clip) = buffer.snapshot() else {
            bail!(tr("Todavía no hay vídeo que guardar", "There's no video to save yet"));
        };
        if shared.saving.swap(true, Ordering::AcqRel) {
            bail!(tr("Ya se está guardando un clip", "A clip is already being saved"));
        }
        let (tx, rx) = async_channel::bounded(1);
        let (saving, dir) = (shared.saving.clone(), PathBuf::from(dir));
        let spawned = std::thread::Builder::new().name("escenaria-clip".into()).spawn(move || {
            let result = recorder::save_clip(&dir, &clip);
            if let Err(e) = &result {
                log::error!("No se pudo guardar el clip: {e:#}");
            }
            saving.store(false, Ordering::Release);
            // Sin receptor la app se está cerrando: el clip ya está en el disco.
            let _ = tx.try_send(result);
        });
        match spawned {
            Ok(worker) => self.inner.output_workers.track(worker),
            Err(e) => {
                shared.saving.store(false, Ordering::Release);
                return Err(e).context(tr("No se pudo iniciar el guardado", "Could not start saving"));
            }
        }
        Ok(rx)
    }
}

#[cfg(test)]
mod tests;
