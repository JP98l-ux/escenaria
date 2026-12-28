// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
// Based on Midulive by midudev (https://github.com/midudev/midulive).
// Modified in December 2026 as Escenaria.
//! Escenaria: alternativa nativa a OBS para Windows. Todo el código `unsafe` (FFI con
//! los frameworks del sistema) vive en `crates/platform`, tras APIs seguras.
#![forbid(unsafe_code)]
// Sin esto Windows abre una consola junto a la app, y cerrarla corta el directo.
// En depuración se conserva para ver el registro.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod i18n;
mod config;
mod engine;
mod logging;
mod obs_import;
mod relay;
mod selftest;
mod twitch;
mod update;
mod youtube;
mod ui;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let import_obs = args.iter().any(|a| a == "--import-obs");
    let selftest = args.iter().any(|a| a == "--selftest");
    logging::init();
    if args.iter().any(|a| a == update::AFTER_UPDATE) {
        update::finish();
    }
    if import_obs || selftest {
        platform::process::attach_parent_console();
    }
    log_system();
    config::import_from_midulive();
    if import_obs {
        std::process::exit(obs_import::cli(&args));
    }
    if selftest {
        // La prueba corre en un hilo, como el motor en la app real.
        std::thread::spawn(move || std::process::exit(selftest::run(&args)));
        platform::process::run_main_loop();
    }
    ui::run();
}

fn log_system() {
    let host = platform::host::host_info();
    log::info!("Escenaria {} · {} {} · {}", env!("CARGO_PKG_VERSION"), host.os_name, host.os_version, host.cpu);
}

