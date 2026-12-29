//! Clips: guardar los últimos segundos, desde el botón, una tecla o el atajo
//! global, y mantener el búfer del motor al día.

use super::{AppIcon, Dock, MainView, on};
use crate::i18n::tr;
use ::platform::hotkey::GlobalHotkey;
use ::platform::keyboard::Shortcut;
use gpui_kit::component::button::Button;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Disableable as _, WindowExt as _};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::path::PathBuf;

/// Atajo global de los clips y por qué no funciona, si es el caso.
#[derive(Default)]
pub(super) struct ClipHotkey {
    /// Texto de la configuración ya aplicado (`None`: clips desactivados).
    applied: Option<String>,
    _registered: Option<GlobalHotkey>,
    problem: Option<&'static str>,
}

/// F1 y F24 (virtual-key de Windows).
const FUNCTION_KEYS: std::ops::RangeInclusive<u16> = 0x70..=0x87;

/// `Ok(None)` sin atajo. Una letra suelta (o con Shift) no vale: dejaría de
/// poder escribirse en todas las apps.
fn parse_hotkey(text: &str) -> Result<Option<Shortcut>, &'static str> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    match Shortcut::parse(text) {
        Ok(s) if s.ctrl || s.alt || FUNCTION_KEYS.contains(&s.key) => Ok(Some(s)),
        _ => Err(tr(
            "Atajo no válido: Ctrl o Alt y una letra o un número, o F1…F24 (p. ej. Ctrl+Shift+F9).",
            "Invalid shortcut: Ctrl or Alt plus a letter or a digit, or F1…F24 (e.g. Ctrl+Shift+F9).",
        )),
    }
}

impl MainView {
    /// Tras cambiar los ajustes de los clips.
    pub fn clips_changed(&mut self, cx: &mut Context<Self>) {
        self.apply_clip_hotkey(cx);
        self.sync_clips(cx);
        self.settings_changed(cx);
    }

    pub fn clip_hotkey_problem(&self) -> Option<&'static str> {
        self.clip_hotkey.problem
    }

    /// Pone el búfer del motor al día en segundo plano: puede abrir un codificador.
    pub(super) fn sync_clips(&mut self, cx: &mut Context<Self>) {
        let needed = self.config.clips.enabled || self.stats.clip_secs.is_some();
        if !needed || std::mem::replace(&mut self.syncing_clips, true) {
            return;
        }
        let (engine, config) = (self.engine.clone(), self.config.clone());
        let synced = cx.background_spawn(async move { engine.sync_clips(&config) });
        cx.spawn(async move |this, cx| {
            let result = synced.await;
            this.update(cx, |this, cx| {
                this.syncing_clips = false;
                if let Err(e) = result {
                    log::warn!("Clips: {e:#}");
                    this.notify_clip(Err(e), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Guarda los últimos segundos y avisa al terminar.
    pub fn save_clip(&mut self, cx: &mut Context<Self>) {
        let started = if self.config.clips.enabled {
            self.engine.save_clip(&self.config.output.record_dir)
        } else {
            Err(anyhow::anyhow!(tr("Activa los clips en Ajustes → Grabación", "Turn on clips in Settings → Recording")))
        };
        cx.spawn(async move |this, cx| {
            let saved = match started {
                Ok(done) => done.recv().await.unwrap_or_else(|e| Err(e.into())),
                Err(e) => Err(e),
            };
            this.update(cx, |this, cx| this.notify_clip(saved, cx)).ok();
        })
        .detach();
    }

    fn notify_clip(&self, saved: anyhow::Result<PathBuf>, cx: &mut Context<Self>) {
        let Some(window) = self.macro_window else { return };
        let notification = match saved {
            Ok(path) => Notification::success(path.file_name().unwrap_or_default().to_string_lossy().to_string())
                .title(tr("Clip guardado", "Clip saved"))
                .on_click(move |_, _, cx| cx.reveal_path(&path)),
            Err(e) => Notification::error(format!("{e:#}")).title(tr("No se pudo guardar el clip", "Couldn't save the clip")),
        };
        // Fuera de esta actualización: el aviso se pinta en la ventana principal.
        cx.defer(move |cx| {
            cx.update_window(window, |_, window, cx| window.push_notification(notification, cx)).ok();
        });
    }

    /// Registra el atajo sólo con los clips activados: mientras tanto, la
    /// combinación sigue libre para las demás apps.
    pub(super) fn apply_clip_hotkey(&mut self, cx: &mut Context<Self>) {
        let wanted = self.config.clips.enabled.then(|| self.config.clips.hotkey.clone());
        if self.clip_hotkey.applied == wanted {
            return;
        }
        // Primero se libera el anterior: el nuevo podría ser la misma combinación.
        self.clip_hotkey = ClipHotkey { applied: wanted.clone(), ..ClipHotkey::default() };
        match wanted.as_deref().map_or(Ok(None), parse_hotkey) {
            Ok(None) => {}
            Err(problem) => self.clip_hotkey.problem = Some(problem),
            // Los tests no tocan el teclado del sistema.
            Ok(Some(_)) if cfg!(test) => {}
            Ok(Some(shortcut)) => self.register_clip_hotkey(shortcut, cx),
        }
    }

    fn register_clip_hotkey(&mut self, shortcut: Shortcut, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded(1);
        let registered = GlobalHotkey::register(shortcut, move || {
            // Llena: ya hay una pulsación pendiente de atender.
            let _ = tx.try_send(());
        });
        match registered {
            Ok(hotkey) => self.clip_hotkey._registered = Some(hotkey),
            Err(e) => {
                log::warn!("No se pudo registrar el atajo {shortcut}: {e}");
                self.clip_hotkey.problem =
                    Some(tr("Otra aplicación ya usa ese atajo: elige otro.", "Another app already uses that shortcut: pick another."));
                return;
            }
        }
        // Termina al soltar el atajo, que cierra el canal.
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                if this.update(cx, |this, cx| this.save_clip(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

impl Dock {
    /// Botón «Guardar clip», si están activados.
    pub(super) fn clip_button(&self, m: &MainView) -> Option<Button> {
        let clips = &m.config.clips;
        let ready = m.stats.clip_secs.is_some();
        clips.enabled.then(|| {
            Button::new("save-clip")
                .w_full()
                .icon(AppIcon::Film.icon())
                .label(trf!("Guardar clip ({} s)", "Save clip ({} s)", clips.seconds))
                .disabled(!ready)
                .tooltip(if ready {
                    tr("Guarda en vídeo los últimos segundos", "Saves the last seconds as a video")
                } else {
                    tr("Disponible al emitir o grabar", "Available while streaming or recording")
                })
                .on_click(on(&self.main, |m, _: &ClickEvent, _, cx| m.save_clip(cx)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::parse_hotkey;

    #[core::prelude::v1::test]
    fn a_plain_letter_is_never_taken_from_other_apps() {
        for ok in ["Ctrl+Shift+F9", "Alt+S", "F13", "Shift+F5"] {
            assert!(matches!(parse_hotkey(ok), Ok(Some(_))), "{ok}");
        }
        for bad in ["S", "Shift+S", "7", "Ctrl+", "Ctrl+Enter"] {
            assert!(parse_hotkey(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_hotkey("  "), Ok(None), "vacío: sin atajo");
    }
}
