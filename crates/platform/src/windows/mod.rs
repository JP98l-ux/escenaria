//! Implementación con las APIs de Windows.

pub mod aac;
pub mod av;
pub mod cg;
pub mod ci;
mod com;
pub mod d3d11;
pub mod dpapi;
pub mod hotkey;
pub mod draw;
pub mod cv;
pub mod input;
pub mod camera;
pub mod cm;
pub mod mf;
mod mf_input;
mod gpu_priority;
mod nv12;
pub(crate) mod pdh;
pub mod process;
pub mod screen;
pub mod wasapi;
pub mod web;

/// Texto UTF-16 terminado en NUL para la API de Win32.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Texto de un búfer UTF-16 de tamaño fijo, hasta el primer NUL.
pub(crate) fn from_wide(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}
