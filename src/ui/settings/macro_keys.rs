//! Ajustes → General → Teclado de macros (sólo en Windows).

use ::platform::keyboard::{self, Shortcut};

use super::{SettingsView, choice, mouse_actions};
use crate::config::{BindingAction, MacroKey};
use crate::i18n::tr;
use crate::ui::main_view::{MacroLearning, MainView, on};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Atajo que se propone al elegir «Enviar atajo»: el de silenciarse en Discord.
const DEFAULT_SHORTCUT: Shortcut = Shortcut { ctrl: true, shift: true, alt: false, key: 0x7C };

/// Campo de texto del atajo de una tecla con la acción «Enviar atajo».
pub(super) struct ShortcutInput {
    key: MacroKey,
    state: Entity<InputState>,
    _sub: Subscription,
}

impl SettingsView {
    /// Crea los campos de los atajos nuevos y quita los que ya no hacen falta.
    /// Se llama al pintar, que es cuando hay ventana para crearlos.
    pub(super) fn sync_shortcut_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shortcuts: Vec<(MacroKey, Shortcut)> = self
            .main
            .read(cx)
            .config
            .macro_keyboard
            .keys
            .iter()
            .filter_map(|b| match b.action {
                BindingAction::SendShortcut(shortcut) => Some((b.key, shortcut)),
                _ => None,
            })
            .collect();
        self.shortcut_inputs.retain(|input| shortcuts.iter().any(|(key, _)| *key == input.key));
        for (key, shortcut) in shortcuts {
            if self.shortcut_inputs.iter().any(|input| input.key == key) {
                continue;
            }
            let state = cx.new(|cx| InputState::new(window, cx).default_value(shortcut.to_string()));
            let _sub = cx.subscribe(&state, move |this: &mut Self, state, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::Change) {
                    return;
                }
                if let Ok(shortcut) = Shortcut::parse(&state.read(cx).value()) {
                    this.main.update(cx, |m, cx| m.set_macro_action(key, BindingAction::SendShortcut(shortcut), cx));
                }
                // Repinta el aviso de atajo no válido.
                cx.notify();
            });
            self.shortcut_inputs.push(ShortcutInput { key, state, _sub });
        }
    }

    pub(super) fn macro_keyboard_section(&self, cx: &App) -> Div {
        let main = &self.main;
        let m = main.read(cx);
        let learning = m.macro_learning;
        let has_device = m.config.macro_keyboard.device.is_some();
        let bindings = m.config.macro_keyboard.keys.clone();
        let scenes: Vec<(u64, String)> = m.config.scenes.iter().map(|s| (s.id, s.name.clone())).collect();
        let theme = cx.theme();
        let rows = bindings.iter().enumerate().map(|(ix, binding)| {
            let key = binding.key;
            let options: Vec<(String, (MacroKey, BindingAction))> =
                macro_actions(&scenes, binding.action).into_iter().map(|(label, action)| (label, (key, action))).collect();
            let shortcut = self.shortcut_inputs.iter().find(|input| input.key == key);
            let invalid = shortcut.is_some_and(|input| Shortcut::parse(&input.state.read(cx).value()).is_err());
            v_flex()
                .py_1p5()
                .child(
                    h_flex()
                        .gap_4()
                        .child(div().w(px(210.)).flex_none().text_sm().child(keyboard::key_name(key.into())))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .child(choice(("macro-action", ix), main, options, (key, binding.action), false, |m, (k, a), cx| {
                                    m.set_macro_action(k, a, cx)
                                }))
                                .when_some(shortcut, |el, input| el.child(div().w(px(160.)).child(Input::new(&input.state).small())))
                                .child(
                                    Button::new(("macro-remove", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Delete)
                                        .tooltip(tr("Quitar esta tecla", "Remove this key"))
                                        .on_click(on(main, move |m, _: &ClickEvent, _, cx| m.remove_macro_key(key, cx))),
                                ),
                        ),
                )
                .when(invalid, |el| {
                    el.child(div().pl(px(226.)).text_xs().text_color(theme.danger).child(tr(
                        "Atajo no válido: Ctrl, Shift o Alt y una letra, un número o F1…F24 (p. ej. Ctrl+Shift+F13).",
                        "Invalid shortcut: Ctrl, Shift or Alt plus a letter, a digit or F1…F24 (e.g. Ctrl+Shift+F13).",
                    )))
                })
        });
        v_flex()
            .pt_3()
            .mt_3()
            .border_t_1()
            .border_color(theme.border)
            .child(div().pb_1().text_sm().font_semibold().child(tr("Teclado de macros", "Macro keyboard")))
            .child(div().pb_2().text_xs().text_color(theme.muted_foreground).child(tr(
                "Un segundo teclado (un teclado numérico, por ejemplo) cuyas teclas lanzan acciones aunque estés en otra app. Las teclas también le llegan a la app que tengas delante.",
                "A second keyboard (a numeric keypad, for example) whose keys trigger actions even while you're in another app. The keys also reach the app in front.",
            )))
            .child(
                div().pb_2().text_sm().text_color(theme.muted_foreground).child(if has_device {
                    tr("Teclado elegido.", "Keyboard chosen.")
                } else {
                    tr("Todavía no has elegido el teclado.", "No keyboard chosen yet.")
                }),
            )
            .when(has_device && bindings.is_empty() && learning == MacroLearning::Off, |el| {
                el.child(
                    div()
                        .py_1p5()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(tr("Todavía no hay teclas asignadas.", "No keys assigned yet.")),
                )
            })
            .children(rows)
            .child(learning_controls(main, learning, has_device, cx))
    }
}

fn learning_controls(main: &Entity<MainView>, learning: MacroLearning, has_device: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let waiting = |text: &'static str| {
        h_flex().pt_2().gap_3().child(div().text_sm().text_color(theme.primary).child(text)).child(
            Button::new("macro-learn-cancel")
                .outline()
                .small()
                .label(tr("Cancelar", "Cancel"))
                .on_click(on(main, |m, _: &ClickEvent, _, cx| m.choose_macro_keyboard(false, cx))),
        )
    };
    match learning {
        MacroLearning::Keyboard => waiting(tr(
            "Pulsa cualquier tecla del teclado que quieras usar para macros…",
            "Press any key on the keyboard you want to use for macros…",
        )),
        MacroLearning::Key => waiting(tr("Pulsa la tecla de macros que quieras asignar…", "Press the macro key you want to assign…")),
        MacroLearning::Off => h_flex()
            .pt_2()
            .gap_3()
            .child(
                Button::new("macro-choose")
                    .outline()
                    .small()
                    .label(if has_device { tr("Cambiar de teclado", "Change keyboard") } else { tr("Elegir teclado", "Choose keyboard") })
                    .on_click(on(main, |m, _: &ClickEvent, _, cx| m.choose_macro_keyboard(true, cx))),
            )
            .child(
                Button::new("macro-learn")
                    .outline()
                    .small()
                    .icon(IconName::Plus)
                    .label(tr("Asignar tecla", "Assign key"))
                    .disabled(!has_device)
                    .on_click(on(main, |m, _: &ClickEvent, _, cx| m.learn_macro_key(true, cx))),
            ),
    }
}

/// Lo que puede hacer una tecla de macros: lo mismo que un botón del ratón,
/// más emitir, grabar y enviar un atajo. `current` conserva el atajo ya escrito.
fn macro_actions(scenes: &[(u64, String)], current: BindingAction) -> Vec<(String, BindingAction)> {
    let shortcut = match current {
        BindingAction::SendShortcut(shortcut) => shortcut,
        _ => DEFAULT_SHORTCUT,
    };
    let mut out = mouse_actions(scenes);
    out.extend([
        (tr("Iniciar o detener la emisión", "Start or stop streaming").into(), BindingAction::ToggleStream),
        (tr("Iniciar o detener la grabación", "Start or stop recording").into(), BindingAction::ToggleRecord),
        (tr("Enviar un atajo de teclado", "Send a keyboard shortcut").into(), BindingAction::SendShortcut(shortcut)),
    ]);
    if !out.iter().any(|(_, action)| *action == current) {
        out.push((tr("Escena borrada (no hace nada)", "Deleted scene (does nothing)").into(), current));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{BindingAction, DEFAULT_SHORTCUT, Shortcut, macro_actions};

    #[test]
    fn keeps_the_written_shortcut_and_flags_deleted_scenes() {
        let custom = BindingAction::SendShortcut(Shortcut::parse("Alt+M").unwrap());
        let actions = macro_actions(&[], custom);
        assert!(actions.iter().any(|(_, a)| *a == custom));
        assert!(!actions.iter().any(|(_, a)| *a == BindingAction::SendShortcut(DEFAULT_SHORTCUT)));

        let deleted = BindingAction::Scene(42);
        let actions = macro_actions(&[], deleted);
        assert_eq!(actions.last().map(|(_, a)| *a), Some(deleted));
    }
}
