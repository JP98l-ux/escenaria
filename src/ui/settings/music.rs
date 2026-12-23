//! Ajustes → Audio → música separada del audio del sistema (ver `engine::music`).

use super::{choice, field};
use crate::config::AudioSettings;
use crate::i18n::tr;
use crate::ui::main_view::{MainView, on};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Reproductores que se ofrecen, por su ejecutable. Otro se puede poner a
/// mano en la configuración (`audio.music_app`).
const MUSIC_APPS: [(&str, &str); 6] = [
    ("Spotify", "Spotify.exe"),
    ("Apple Music", "AppleMusic.exe"),
    ("TIDAL", "TIDAL.exe"),
    ("foobar2000", "foobar2000.exe"),
    ("MusicBee", "MusicBee.exe"),
    ("VLC", "vlc.exe"),
];

fn app_choices(current: &str) -> Vec<(String, String)> {
    let mut options: Vec<(String, String)> =
        MUSIC_APPS.iter().map(|(name, exe)| (name.to_string(), exe.to_string())).collect();
    // Uno escrito a mano en la config se muestra tal cual en vez de «—».
    if !options.iter().any(|(_, exe)| exe == current) {
        options.push((current.to_string(), current.to_string()));
    }
    options
}

pub(super) fn music_fields(main: &Entity<MainView>, audio: &AudioSettings, cx: &App) -> Div {
    let system_off = !audio.system_enabled;
    v_flex()
        .child(field(
            tr("Separar la música", "Separate the music"),
            Some(tr(
                "La música del programa elegido suena en el directo, pero no se guarda en la grabación ni en el VOD \
                 de Twitch (con Enhanced Broadcasting; sin él, el VOD la lleva). Se puede activar y desactivar en \
                 pleno directo.",
                "Music from the chosen app plays live, but isn't saved in the recording or the Twitch VOD (with \
                 Enhanced Broadcasting; without it, the VOD keeps it). You can turn it on and off mid-stream.",
            )),
            Switch::new("music-split").checked(audio.music_split).disabled(system_off).on_change(on(
                main,
                |m, on: &bool, _, cx| {
                    m.config.audio.music_split = *on;
                    m.audio_changed(cx);
                },
            )),
            cx,
        ))
        .child(field(
            tr("Programa de música", "Music app"),
            None,
            choice("music-app", main, app_choices(&audio.music_app), audio.music_app.clone(), system_off, |m, app, cx| {
                m.config.audio.music_app = app;
                m.audio_changed(cx);
            }),
            cx,
        ))
}

#[cfg(test)]
mod tests {
    use super::{MUSIC_APPS, app_choices};
    use crate::config::{DEFAULT_MUSIC_APP, is_valid_music_app};

    #[test]
    fn offered_apps_are_valid_and_a_custom_one_is_kept() {
        assert!(MUSIC_APPS.iter().all(|(_, exe)| is_valid_music_app(exe)));
        assert_eq!(MUSIC_APPS[0].1, DEFAULT_MUSIC_APP);
        assert_eq!(app_choices(DEFAULT_MUSIC_APP).len(), MUSIC_APPS.len());
        assert_eq!(app_choices("Otro.exe").last().map(|(_, exe)| exe.as_str()), Some("Otro.exe"));
    }
}
