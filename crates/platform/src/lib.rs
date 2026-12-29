// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
// Based on Midulive by midudev (https://github.com/midudev/midulive).
// Modified in December 2026 as Escenaria.
//! Capa segura sobre las APIs de Windows que usa Escenaria.
//!
//! Todo el código `unsafe` del proyecto vive en este crate: llamadas FFI
//! (Direct3D 11, Media Foundation, WASAPI, WebView2, Win32), callbacks COM
//! propios (`#[implement]`) y el acceso a la memoria de los frames.
//!
//! Cada función pública es segura con cualquier argumento: los requisitos de
//! cada llamada se comprueban o se garantizan aquí, y cada bloque `unsafe`
//! explica por qué es correcto. La aplicación (`escenaria`) declara
//! `#![forbid(unsafe_code)]` y sólo usa estas APIs.

#![deny(unsafe_op_in_unsafe_fn)]

mod windows;
pub use windows::{aac, av, camera, cg, ci, cm, cv, d3d11, dpapi, draw, hotkey, input, mf, process, screen, wasapi, web};

pub mod host;
pub mod keyboard;

