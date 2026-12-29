//! Ajustes → Grabación → clips de los últimos segundos y lo que consumen.

use super::{SettingsView, choice, field};
use crate::config::{CLIP_SECONDS, Canvas, Config};
use crate::engine::replay::MAX_BYTES;
use crate::i18n::tr;
use crate::ui::main_view::{MainView, on};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Memoria aproximada del búfer, en MB, según de qué codificador salga.
fn memory_mb(config: &Config) -> u64 {
    let video = &config.video;
    let stream = config.stream_bitrate(Canvas::Main);
    let recording = config.output.record_quality.bitrate_kbps(video.width, video.height, video.fps);
    // Grabando a la vez se toma el de la emisión: el peor caso es sólo grabar.
    let video_kbps = if config.clips.always { stream } else { recording.unwrap_or(stream).max(stream) };
    let kbps = u64::from(video_kbps + config.output.audio_bitrate_kbps);
    (kbps * u64::from(config.clips.seconds) / 8 / 1000).min(MAX_BYTES as u64 / 1_000_000)
}

fn cost_summary(config: &Config) -> String {
    let mb = memory_mb(config);
    let enhanced = config.destinations.iter().any(|d| d.enabled && d.uses_enhanced(config));
    if config.clips.always {
        trf!(
            "Consumo: sube. El codificador de vídeo trabaja todo el tiempo, aunque no emitas ni grabes (más uso de GPU, y de batería en un portátil), y ocupa hasta unos {mb} MB de memoria.",
            "Usage: higher. The video encoder works all the time, even when you're not streaming or recording (more GPU use, and battery on a laptop), and it takes up to about {mb} MB of memory."
        )
    } else if enhanced {
        trf!(
            "Consumo: hasta unos {mb} MB de memoria mientras emites o grabas. Emitiendo sólo con Enhanced Broadcasting hace falta además un codificador propio (más uso de GPU).",
            "Usage: up to about {mb} MB of memory while streaming or recording. Streaming only with Enhanced Broadcasting also needs a separate encoder (more GPU use)."
        )
    } else {
        trf!(
            "Consumo: hasta unos {mb} MB de memoria mientras emites o grabas. Reutiliza el vídeo ya codificado: no añade carga a la GPU.",
            "Usage: up to about {mb} MB of memory while streaming or recording. It reuses the video already encoded: no extra GPU load."
        )
    }
}

impl SettingsView {
    pub(super) fn clip_hotkey_input(
        config: &Config,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Subscription) {
        let state = cx.new(|cx| InputState::new(window, cx).default_value(config.clips.hotkey.clone()).placeholder("Ctrl+Shift+F9"));
        let sub = cx.subscribe(&state, |this: &mut Self, state, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                let hotkey = state.read(cx).value().trim().to_string();
                this.main.update(cx, |m, cx| {
                    m.config.clips.hotkey = hotkey;
                    m.clips_changed(cx);
                });
            }
        });
        (state, sub)
    }

    pub(super) fn clip_section(&self, m: &MainView, cx: &App) -> Div {
        let theme = cx.theme();
        let main = &self.main;
        let clips = &m.config.clips;
        v_flex()
            .pt_3()
            .mt_3()
            .border_t_1()
            .border_color(theme.border)
            .child(div().pb_1().text_sm().font_semibold().child(tr("Clips", "Clips")))
            .child(field(
                tr("Guardar los últimos segundos", "Save the last seconds"),
                Some(tr(
                    "Tiene siempre a mano lo último que ha pasado y lo guarda como vídeo cuando quieras, en la carpeta de grabaciones.",
                    "Keeps what just happened at hand and saves it as a video whenever you want, in the recordings folder.",
                )),
                Switch::new("clips-enabled").checked(clips.enabled).on_change(on(main, |m, on: &bool, _, cx| {
                    m.config.clips.enabled = *on;
                    m.clips_changed(cx);
                })),
                cx,
            ))
            .when(clips.enabled, |el| el.child(self.clip_options(m, cx)))
    }

    fn clip_options(&self, m: &MainView, cx: &App) -> Div {
        let theme = cx.theme();
        let main = &self.main;
        let clips = &m.config.clips;
        let when = vec![
            (tr("Al emitir o grabar (recomendado)", "While streaming or recording (recommended)").to_string(), false),
            (tr("Siempre", "Always").to_string(), true),
        ];
        v_flex()
            .child(field(
                tr("Duración", "Length"),
                None,
                choice("clip-seconds", main, CLIP_SECONDS.map(|s| (format!("{s} s"), s)).into(), clips.seconds, false, |m, s, cx| {
                    m.config.clips.seconds = s;
                    m.clips_changed(cx);
                }),
                cx,
            ))
            .child(field(
                tr("Cuándo", "When"),
                None,
                choice("clip-when", main, when, clips.always, false, |m, always, cx| {
                    m.config.clips.always = always;
                    m.clips_changed(cx);
                }),
                cx,
            ))
            .child(field(
                tr("Atajo de teclado", "Keyboard shortcut"),
                Some(tr("Funciona aunque estés en otra app. Vacío: ninguno.", "Works while you're in another app. Empty: none.")),
                v_flex()
                    .gap_1()
                    .child(div().w(px(160.)).child(Input::new(&self.clip_hotkey).small()))
                    .when_some(m.clip_hotkey_problem(), |el, problem| {
                        el.child(div().text_xs().text_color(theme.danger).child(problem))
                    }),
                cx,
            ))
            .child(
                div()
                    .pt_1()
                    .text_xs()
                    .text_color(if clips.always { theme.warning } else { theme.muted_foreground })
                    .child(cost_summary(&m.config)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RecordQuality;

    #[core::prelude::v1::test]
    fn memory_estimate_follows_the_encoder_in_use() {
        let mut config = Config::default();
        config.output.video_bitrate_kbps = 6000;
        config.output.audio_bitrate_kbps = 160;
        config.output.record_quality = RecordQuality::SameAsStream;
        config.clips.seconds = 60;
        assert_eq!(memory_mb(&config), 46);
        config.output.record_quality = RecordQuality::High;
        assert!(memory_mb(&config) > 100, "sólo grabando sale de la grabación");
        config.clips.always = true;
        assert_eq!(memory_mb(&config), 46, "siempre activos usan el de la emisión");
        config.output.video_bitrate_kbps = 150_000;
        config.clips.seconds = 120;
        assert!(memory_mb(&config) <= MAX_BYTES as u64 / 1_000_000);
    }
}
