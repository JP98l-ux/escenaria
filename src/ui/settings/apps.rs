//! Ajustes → Audio → captar todo el audio del sistema o sólo unos programas.

use super::{SettingsView, choice, field};
use crate::config::{AudioSettings, MAX_AUDIO_APPS, app_name, is_valid_app_exe};
use crate::i18n::tr;
use crate::ui::main_view::on;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::time::Duration;

/// Cada cuánto se actualiza la lista de programas con audio mientras se ve.
const REFRESH: Duration = Duration::from_secs(1);

/// Los que se pueden añadir: con audio abierto y aún sin elegir.
fn addable(sounding: &[String], audio: &AudioSettings) -> Vec<String> {
    let chosen = |exe: &str| audio.system_apps.iter().any(|app| app.exe.eq_ignore_ascii_case(exe));
    sounding.iter().filter(|exe| is_valid_app_exe(exe) && !chosen(exe)).cloned().collect()
}

impl SettingsView {
    /// Lista los programas con audio en segundo plano, sólo mientras hace falta.
    /// Termina al cerrarse Ajustes.
    pub(super) fn watch_audio_apps(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(wanted) = this.read_with(cx, |this, cx| this.shows_audio_apps(cx)) else { break };
                if wanted {
                    let apps = cx.background_spawn(async { ::platform::wasapi::apps_with_audio() }).await;
                    let updated = this.update(cx, |this, cx| {
                        if this.sounding_apps != apps {
                            this.sounding_apps = apps;
                            cx.notify();
                        }
                    });
                    if updated.is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(REFRESH).await;
            }
        })
        .detach();
    }

    fn shows_audio_apps(&self, cx: &App) -> bool {
        let audio = &self.main.read(cx).config.audio;
        // Los tests no consultan el audio del equipo.
        !cfg!(test) && self.tab == super::AUDIO_TAB && audio.system_enabled && audio.system_apps_only
    }

    pub(super) fn app_fields(&self, audio: &AudioSettings, cx: &App) -> Div {
        let scopes = vec![
            (tr("Todo lo que suena", "Everything that plays").to_string(), false),
            (tr("Sólo las aplicaciones que elija", "Only the apps I choose").to_string(), true),
        ];
        v_flex()
            .child(field(
                tr("Qué se capta", "What to capture"),
                Some(tr(
                    "Con aplicaciones elegidas no se cuelan las demás ni los avisos de Windows. Cada una tiene su volumen \
                     en el mezclador, y vuelve sola si la cierras y la abres.",
                    "With chosen apps, other apps and Windows sounds stay out. Each one has its own volume in the mixer \
                     and comes back by itself if you close and reopen it.",
                )),
                choice("system-scope", &self.main, scopes, audio.system_apps_only, !audio.system_enabled, |m, only, cx| {
                    m.config.audio.system_apps_only = only;
                    m.audio_changed(cx);
                }),
                cx,
            ))
            .when(audio.system_apps_only, |el| {
                el.child(field(tr("Aplicaciones", "Apps"), None, self.app_list(audio, cx), cx))
            })
    }

    fn app_list(&self, audio: &AudioSettings, cx: &App) -> Div {
        let rows = audio.system_apps.iter().enumerate().map(|(ix, app)| {
            let exe = app.exe.clone();
            h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().truncate().text_sm().child(app.name().to_string()))
                .child(
                    Button::new(("remove-app", ix))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Delete)
                        .tooltip(tr("Dejar de captarla", "Stop capturing it"))
                        .on_click(on(&self.main, move |m, _: &ClickEvent, _, cx| m.remove_audio_app(&exe, cx))),
                )
        });
        v_flex()
            .gap_1p5()
            .when(audio.system_apps.is_empty(), |el| {
                el.child(div().text_xs().text_color(cx.theme().warning).child(tr(
                    "Sin ninguna aplicación no se capta audio del sistema.",
                    "With no apps, no system audio is captured.",
                )))
            })
            .children(rows)
            .child(h_flex().child(self.add_app_menu(audio)))
    }

    fn add_app_menu(&self, audio: &AudioSettings) -> impl IntoElement + use<> {
        let options = addable(&self.sounding_apps, audio);
        let main = self.main.downgrade();
        let full = audio.system_apps.len() >= MAX_AUDIO_APPS;
        Button::new("add-app")
            .outline()
            .small()
            .icon(IconName::Plus)
            .label(tr("Añadir aplicación", "Add app"))
            .disabled(full || !audio.system_enabled)
            .when(full, |b| b.tooltip(tr("No caben más aplicaciones", "No room for more apps")))
            .dropdown_menu(move |mut menu, _, _| {
                if options.is_empty() {
                    let empty = tr("Ninguna otra con audio: haz que suene y vuelve a abrir", "No others with audio: play something and reopen");
                    return menu.item(PopupMenuItem::new(empty).disabled(true));
                }
                for exe in &options {
                    let (main, exe) = (main.clone(), exe.clone());
                    menu = menu.item(PopupMenuItem::new(app_name(&exe).to_string()).on_click(move |_, _, cx| {
                        main.update(cx, |m, cx| m.add_audio_app(&exe, cx)).ok();
                    }));
                }
                menu
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn chosen_apps_are_not_offered_again() {
        let mut audio = AudioSettings::default();
        audio.add_app("Discord.exe");
        let sounding = ["discord.exe", "Juego.exe", "sin-extension"].map(String::from);
        assert_eq!(addable(&sounding, &audio), ["Juego.exe"]);
    }
}
