//! Música separada: lo que suena por un programa (p. ej. Spotify) se capta
//! aparte del resto del audio del sistema. El directo la lleva; la grabación
//! y la pista de VOD de Twitch, no (ver `audio::Mixer::add_clean`).
//!
//! Sólo en Windows: necesita la captura por proceso de WASAPI.

use super::flv;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub const SUPPORTED: bool = true;

/// Audio que guarda la grabación: el de la mezcla sin la música, si existe.
pub const RECORDED_AUDIO: u8 = if SUPPORTED { flv::CLEAN_AUDIO } else { 0 };

/// Qué programa se separa ahora (`None`: ninguno). La captura del sistema lo
/// consulta y se reabre cuando cambia (`generation`).
#[derive(Default)]
pub struct MusicSplit {
    app: Mutex<Option<String>>,
    generation: AtomicU64,
}

impl MusicSplit {
    pub fn set(&self, app: Option<&str>) {
        let app = app.map(str::trim).filter(|a| !a.is_empty()).map(str::to_string);
        let mut current = self.app.lock();
        if *current != app {
            *current = app;
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// El programa separado y la versión del ajuste (cambia con cada `set` distinto).
    pub fn current(&self) -> (u64, Option<String>) {
        let app = self.app.lock();
        (self.generation.load(Ordering::Relaxed), app.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_changes_bump_the_generation() {
        let split = MusicSplit::default();
        assert_eq!(split.current(), (0, None));
        split.set(Some("  Spotify.exe "));
        assert_eq!(split.current(), (1, Some("Spotify.exe".into())));
        split.set(Some("Spotify.exe"));
        assert_eq!(split.current().0, 1, "el mismo programa no reabre la captura");
        split.set(Some(""));
        assert_eq!(split.current(), (2, None));
        split.set(None);
        assert_eq!(split.current().0, 2);
    }
}
