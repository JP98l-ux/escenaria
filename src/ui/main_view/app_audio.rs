//! Mezclador: volumen, silencio y nivel de cada programa cuando sólo se captan
//! los elegidos (ver `AudioSettings::captured_apps`).

use super::{AppIcon, Dock, MainView, meters, on, palette};
use crate::config::{AppAudio, AudioSettings};
use crate::i18n::tr;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Volumen de un programa en el mezclador.
pub(super) struct AppSlider {
    exe: String,
    state: Entity<SliderState>,
    _sub: Subscription,
}

impl MainView {
    /// Un control de volumen por programa elegido; los que siguen se conservan.
    pub(super) fn sync_app_sliders(&mut self, cx: &mut Context<Self>) {
        let apps = &self.config.audio.system_apps;
        self.app_sliders.retain(|slider| apps.iter().any(|app| app.exe == slider.exe));
        let missing: Vec<AppAudio> =
            apps.iter().filter(|app| !self.app_sliders.iter().any(|s| s.exe == app.exe)).cloned().collect();
        for app in missing {
            let state = cx.new(|_| SliderState::new().min(0.).max(1.5).step(0.01).default_value(app.volume));
            let exe = app.exe.clone();
            let _sub = cx.subscribe(&state, move |this: &mut Self, _, ev: &SliderEvent, cx| match ev {
                SliderEvent::Change(v) => {
                    this.edit_app(&exe, |app| app.volume = v.start());
                    this.audio_volume_dragging(cx);
                }
                SliderEvent::Release(v) => {
                    this.edit_app(&exe, |app| app.volume = v.start());
                    this.audio_changed(cx);
                }
            });
            self.app_sliders.push(AppSlider { exe: app.exe, state, _sub });
        }
    }

    fn edit_app(&mut self, exe: &str, edit: impl FnOnce(&mut AppAudio)) {
        if let Some(app) = self.config.audio.system_apps.iter_mut().find(|app| app.exe == exe) {
            edit(app);
        }
    }

    /// Ajustes → Audio: capta también `exe`.
    pub fn add_audio_app(&mut self, exe: &str, cx: &mut Context<Self>) {
        if self.config.audio.add_app(exe) {
            self.audio_changed(cx);
        }
    }

    pub fn remove_audio_app(&mut self, exe: &str, cx: &mut Context<Self>) {
        self.config.audio.system_apps.retain(|app| app.exe != exe);
        self.audio_changed(cx);
    }
}

/// Hueco de cada programa elegido en `Levels::apps`. El de la música separada
/// no tiene: va por su cuenta.
fn level_indexes(audio: &AudioSettings) -> impl Iterator<Item = (&AppAudio, Option<usize>)> {
    let music = audio.separated_music_app();
    let mut next = 0;
    audio.captured_apps().into_iter().flatten().map(move |app| {
        let is_music = music.is_some_and(|music| music.eq_ignore_ascii_case(&app.exe));
        let ix = (!is_music).then_some(next);
        next += usize::from(!is_music);
        (app, ix)
    })
}

/// Vúmetros en color (los demás van en gris), por pares de barras.
pub(super) fn active_meters(audio: &AudioSettings) -> [bool; meters::BARS / 2] {
    let mut active = [false; meters::BARS / 2];
    let system = audio.system_enabled && !audio.system_muted;
    active[0] = audio.mic_enabled && !audio.mic_muted;
    active[1] = system;
    active[2] = true;
    for (app, ix) in level_indexes(audio) {
        if let Some(ix) = ix {
            active[meters::app_bar(ix) / 2] = system && !app.muted;
        }
    }
    active
}

/// Qué se capta, para el canal del audio del sistema.
pub(super) fn capture_summary(audio: &AudioSettings) -> &'static str {
    match audio.captured_apps() {
        None => tr("Todo lo que suena en el equipo (excepto Escenaria)", "Everything playing on the computer (except Escenaria)"),
        Some([]) => tr("Sin aplicaciones: elígelas en Ajustes → Audio", "No apps: choose them in Settings → Audio"),
        Some(_) => tr("Sólo las aplicaciones elegidas", "Only the chosen apps"),
    }
}

impl Dock {
    pub(super) fn app_channels(&self, m: &MainView, cx: &App) -> Div {
        let audio = &m.config.audio;
        let live = self.meters.read(cx).apps_live;
        // Los huecos de programas quitados no se deben seguir pintando.
        self.meter_slots.borrow_mut()[meters::app_bar(0)..].fill(None);
        v_flex().children(level_indexes(audio).enumerate().filter_map(|(row, (app, level))| {
            let slider = m.app_sliders.iter().find(|s| s.exe == app.exe)?;
            let state = match level {
                None => tr("música separada", "separate music"),
                Some(ix) if audio.system_enabled && !live[ix] => tr("sin señal", "no signal"),
                Some(_) => "",
            };
            Some(self.app_channel(row, app, level, state, slider, audio, cx))
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn app_channel(
        &self,
        row: usize,
        app: &AppAudio,
        level: Option<usize>,
        state: &'static str,
        slider: &AppSlider,
        audio: &AudioSettings,
        cx: &App,
    ) -> Div {
        let muted = app.muted;
        let exe = app.exe.clone();
        let audible = audio.system_enabled && !audio.system_muted && !muted;
        v_flex()
            .gap_1()
            .pl_5()
            .pr_3()
            .pb_2()
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(div().min_w_0().truncate().text_xs().child(app.name().to_string()))
                    .child(div().flex_none().text_xs().text_color(cx.theme().muted_foreground).child(state)),
            )
            .when_some(level, |el, ix| el.child(self.meter(meters::app_bar(ix), audible, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new(("mute-app", row))
                            .ghost()
                            .xsmall()
                            .icon(if muted { AppIcon::VolumeOff.icon() } else { AppIcon::Volume.icon() })
                            .when(muted, |b| b.text_color(palette::live()))
                            .tooltip(if muted { tr("Activar sonido", "Unmute") } else { tr("Silenciar", "Mute") })
                            .on_click(on(&self.main, move |m, _: &ClickEvent, _, cx| {
                                m.edit_app(&exe, |app| app.muted = !app.muted);
                                m.audio_changed(cx);
                            })),
                    )
                    .child(div().flex_1().child(Slider::new(&slider.state).disabled(!audio.system_enabled))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn the_separated_music_app_has_no_meter_of_its_own() {
        let mut audio = AudioSettings { system_enabled: true, music_split: true, system_apps_only: true, ..Default::default() };
        for exe in ["Juego.exe", "Spotify.exe", "Discord.exe"] {
            audio.add_app(exe);
        }
        audio.system_apps[2].muted = true;
        assert_eq!(level_indexes(&audio).map(|(_, ix)| ix).collect::<Vec<_>>(), [Some(0), None, Some(1)]);
        assert_eq!(active_meters(&audio)[3..5], [true, false]);
        audio.system_apps_only = false;
        assert_eq!(level_indexes(&audio).count(), 0);
    }
}
