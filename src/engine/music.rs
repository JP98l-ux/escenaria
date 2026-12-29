//! Música separada: lo que suena por un programa (p. ej. Spotify) se capta
//! aparte del resto del audio del sistema. El directo la lleva; la grabación
//! y la pista de VOD de Twitch, no (ver `audio::Mixer::add_clean`).
//!
//! Sólo en Windows: necesita la captura por proceso de WASAPI.

use super::flv;

pub const SUPPORTED: bool = true;

/// Audio que guarda la grabación: el de la mezcla sin la música, si existe.
pub const RECORDED_AUDIO: u8 = if SUPPORTED { flv::CLEAN_AUDIO } else { 0 };
