//! Teclado de macros: elegirlo, asignar teclas y lanzar sus acciones.
//!
//! La captura (`platform::keyboard`) avisa en su propio hilo; las pulsaciones
//! llegan aquí por un canal y se atienden en la ventana principal, porque
//! emitir y grabar pueden preguntar o avisar.

use ::platform::keyboard::{self, KeyboardEvent, MacroKeyboard};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Window};

use super::MainView;
use crate::config::{BindingAction, MacroKey, MacroKeyBinding};
use crate::i18n::tr;

/// Qué espera Ajustes → General del teclado de macros.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MacroLearning {
    #[default]
    Off,
    /// La próxima tecla de cualquier teclado lo elige.
    Keyboard,
    /// La próxima tecla del teclado de macros se asigna.
    Key,
}

impl MainView {
    /// La ventana donde se atienden las teclas. Hasta tenerla no se captura nada.
    pub(in crate::ui) fn attach_macro_window(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) {
        self.macro_window = Some(window);
        self.apply_macro_keyboard(cx);
        self.apply_clip_hotkey(cx);
    }

    /// Ajustes → General: la próxima tecla elige el teclado (`false` cancela).
    pub fn choose_macro_keyboard(&mut self, on: bool, cx: &mut Context<Self>) {
        self.set_macro_learning(if on { MacroLearning::Keyboard } else { MacroLearning::Off }, cx);
    }

    /// Ajustes → General: la próxima tecla del teclado de macros se asigna (`false` cancela).
    pub fn learn_macro_key(&mut self, on: bool, cx: &mut Context<Self>) {
        self.set_macro_learning(if on { MacroLearning::Key } else { MacroLearning::Off }, cx);
    }

    fn set_macro_learning(&mut self, learning: MacroLearning, cx: &mut Context<Self>) {
        self.macro_learning = learning;
        self.apply_macro_keyboard(cx);
        cx.notify();
    }

    pub fn set_macro_action(&mut self, key: MacroKey, action: BindingAction, cx: &mut Context<Self>) {
        if let Some(binding) = self.config.macro_keyboard.keys.iter_mut().find(|b| b.key == key) {
            binding.action = action;
            self.settings_changed(cx);
        }
    }

    pub fn remove_macro_key(&mut self, key: MacroKey, cx: &mut Context<Self>) {
        self.config.macro_keyboard.keys.retain(|b| b.key != key);
        self.settings_changed(cx);
    }

    /// Llega del hilo de captura a través de `apply_macro_keyboard`.
    pub(in crate::ui) fn macro_keyboard_event(&mut self, event: KeyboardEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            KeyboardEvent::Selected { device } => {
                self.config.macro_keyboard.device = Some(device);
                self.macro_learning = MacroLearning::Off;
                self.settings_changed(cx);
            }
            KeyboardEvent::Pressed(code) => self.macro_key_pressed(code.into(), window, cx),
        }
    }

    fn macro_key_pressed(&mut self, key: MacroKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.macro_learning == MacroLearning::Key {
            self.macro_learning = MacroLearning::Off;
            let keys = &mut self.config.macro_keyboard.keys;
            if !keys.iter().any(|b| b.key == key) {
                keys.push(MacroKeyBinding { key, action: BindingAction::NextScene });
            }
            self.settings_changed(cx);
            return;
        }
        let action = self.config.macro_keyboard.keys.iter().find(|b| b.key == key).map(|b| b.action);
        if let Some(action) = action {
            self.run_macro_action(action, window, cx);
        }
    }

    fn run_macro_action(&mut self, action: BindingAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            BindingAction::ToggleStream => self.toggle_stream(window, cx),
            BindingAction::ToggleRecord => self.toggle_record(window, cx),
            BindingAction::SendShortcut(shortcut) => {
                if let Err(error) = keyboard::send_shortcut(shortcut) {
                    log::warn!("No se pudo enviar el atajo {shortcut}: {error}");
                    window.push_notification(
                        Notification::error(shortcut.to_string())
                            .title(tr("No se pudo enviar el atajo", "Couldn't send the shortcut")),
                        cx,
                    );
                }
            }
            common => self.run_mouse_action(common, cx),
        }
    }

    /// La captura se crea al elegir el primer teclado; después sólo cambia
    /// qué teclado escucha.
    fn apply_macro_keyboard(&mut self, cx: &mut Context<Self>) {
        let wanted = self.macro_learning != MacroLearning::Off || self.config.macro_keyboard.device.is_some();
        // En los tests no se toca el teclado del sistema.
        if self.macro_keyboard.is_none() && wanted && keyboard::SUPPORTED && !cfg!(test) {
            if let Some(window) = self.macro_window {
                self.macro_keyboard = Some(self.start_macro_keyboard(window, cx));
            }
        }
        let Some(listener) = &self.macro_keyboard else {
            return;
        };
        if self.macro_learning == MacroLearning::Keyboard {
            listener.select_next();
        } else {
            listener.set_device(self.config.macro_keyboard.device.clone());
        }
    }

    fn start_macro_keyboard(&self, window: AnyWindowHandle, cx: &mut Context<Self>) -> MacroKeyboard {
        let (tx, rx) = async_channel::unbounded::<KeyboardEvent>();
        let listener = MacroKeyboard::start(move |event| {
            // Sin receptor la app se está cerrando: nada que hacer.
            let _ = tx.try_send(event);
        });
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let handled = cx.update_window(window, |_, window, cx| {
                    this.update(cx, |this, cx| this.macro_keyboard_event(event, window, cx))
                });
                if !matches!(handled, Ok(Ok(()))) {
                    break;
                }
            }
        })
        .detach();
        listener
    }
}
