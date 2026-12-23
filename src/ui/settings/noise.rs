//! Ajustes → Audio → supresión de ruido y puerta del micrófono (ver `engine::noise`).

use super::{choice, field};
use crate::config::AudioSettings;
use crate::i18n::tr;
use crate::ui::main_view::{MainView, on};
use gpui_kit::component::button::Button;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Umbrales de la puerta que se ofrecen (dBFS): de micro silencioso a sala ruidosa.
const GATE_THRESHOLDS: [(f32, &str, &str); 4] = [
    (-55.0, "Suave (−55 dB)", "Gentle (−55 dB)"),
    (-45.0, "Normal (−45 dB)", "Normal (−45 dB)"),
    (-38.0, "Firme (−38 dB)", "Firm (−38 dB)"),
    (-30.0, "Fuerte (−30 dB)", "Strong (−30 dB)"),
];

fn gate_choices(current: f32) -> Vec<(String, f32)> {
    let mut options: Vec<(String, f32)> =
        GATE_THRESHOLDS.iter().map(|&(db, es, en)| (tr(es, en).to_string(), db)).collect();
    // Un valor editado a mano en la config se muestra tal cual en vez de «—».
    if !options.iter().any(|(_, db)| *db == current) {
        options.push((format!("{current:.0} dB"), current));
    }
    options
}

/// Activa o para la escucha; si no se puede abrir, lo avisa.
fn toggle_mic_monitor(m: &mut MainView, window: &mut Window, cx: &mut Context<MainView>) {
    if m.engine.is_mic_monitoring() {
        m.engine.stop_mic_monitor();
    } else if let Err(error) = m.engine.start_mic_monitor() {
        log::warn!("Escucha del micrófono: {error:#}");
        window.push_notification(
            Notification::error(error.to_string()).title(tr("No se pudo escuchar el micrófono", "Couldn't monitor the mic")),
            cx,
        );
    }
    cx.notify();
}

fn monitor_field(main: &Entity<MainView>, mic_off: bool, cx: &App) -> Div {
    let engine = &main.read(cx).engine;
    let monitoring = engine.is_mic_monitoring();
    let busy = engine.is_streaming() || engine.is_recording();
    let label = if monitoring { tr("Dejar de escuchar", "Stop monitoring") } else { tr("Escuchar", "Monitor") };
    field(
        tr("Escuchar el micrófono", "Monitor the mic"),
        Some(tr(
            "Oyes tu voz ya procesada para ajustar los filtros. Usa auriculares: con altavoces el micro se acopla. \
             Llega con algo de retraso y se para al emitir, grabar o cerrar Ajustes.",
            "Hear your processed voice to tune the filters. Use headphones: with speakers the mic feeds back. \
             It arrives slightly delayed and stops when you stream, record or close Settings.",
        )),
        Button::new("mic-monitor")
            .outline()
            .small()
            .label(label)
            .disabled(!monitoring && (mic_off || busy))
            .on_click(on(main, |m, _: &ClickEvent, window, cx| toggle_mic_monitor(m, window, cx))),
        cx,
    )
}

pub(super) fn noise_fields(main: &Entity<MainView>, audio: &AudioSettings, cx: &App) -> Div {
    let mic_off = !audio.mic_enabled;
    v_flex()
        .when(crate::engine::monitor::SUPPORTED, |el| el.child(monitor_field(main, mic_off, cx)))
        .child(field(
            tr("Supresión de ruido", "Noise suppression"),
            Some(tr(
                "Quita el ruido de fondo constante (ventilador, teclado, zumbido) con RNNoise. Con mucho ruido la \
                 voz puede sonar algo metálica. Añade unos 20 ms de retraso a la voz.",
                "Removes steady background noise (fans, keyboard, hum) with RNNoise. With heavy noise your voice \
                 may sound slightly robotic. Adds about 20 ms of delay to your voice.",
            )),
            Switch::new("noise-suppression").checked(audio.noise_suppression).disabled(mic_off).on_change(on(
                main,
                |m, on: &bool, _, cx| {
                    m.config.audio.noise_suppression = *on;
                    m.audio_changed(cx);
                },
            )),
            cx,
        ))
        .child(field(
            tr("Puerta de ruido", "Noise gate"),
            Some(tr(
                "Silencia el micrófono mientras no hablas. Si se come el principio de las palabras, baja el umbral.",
                "Mutes the mic while you aren't talking. If it cuts the start of your words, lower the threshold.",
            )),
            h_flex()
                .gap_2()
                .child(choice(
                    "noise-gate-threshold",
                    main,
                    gate_choices(audio.noise_gate_threshold_db),
                    audio.noise_gate_threshold_db,
                    mic_off || !audio.noise_gate,
                    |m, db, cx| {
                        m.config.audio.noise_gate_threshold_db = db;
                        m.audio_changed(cx);
                    },
                ))
                .child(Switch::new("noise-gate").checked(audio.noise_gate).disabled(mic_off).on_change(on(
                    main,
                    |m, on: &bool, _, cx| {
                        m.config.audio.noise_gate = *on;
                        m.audio_changed(cx);
                    },
                ))),
            cx,
        ))
}

#[cfg(test)]
mod tests {
    use super::{GATE_THRESHOLDS, gate_choices};
    use crate::engine::noise::{GATE_MAX_DB, GATE_MIN_DB};

    #[test]
    fn gate_choices_are_in_range_and_keep_a_custom_value() {
        assert!(GATE_THRESHOLDS.iter().all(|(db, ..)| (GATE_MIN_DB..=GATE_MAX_DB).contains(db)));
        assert_eq!(gate_choices(-45.0).len(), GATE_THRESHOLDS.len());
        let custom = gate_choices(-50.0);
        assert_eq!(custom.last().map(|(_, db)| *db), Some(-50.0));
    }
}
