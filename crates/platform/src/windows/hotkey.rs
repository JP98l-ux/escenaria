//! Atajo de teclado global: funciona con cualquier app delante. Windows avisa
//! sólo de esa combinación (`RegisterHotKey`): no se observa ninguna otra tecla.

use crate::keyboard::Shortcut;
use std::sync::mpsc;
use std::thread::JoinHandle;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, PostThreadMessageW, WM_HOTKEY, WM_QUIT};

/// Único atajo de cada hilo: el identificador no necesita variar.
const HOTKEY_ID: i32 = 1;

/// Atajo registrado; se libera al soltarlo.
pub struct GlobalHotkey {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl GlobalHotkey {
    /// `on_press` se llama en el hilo del atajo: debe volver enseguida. Falla si
    /// otra app ya tiene esa combinación.
    pub fn register(shortcut: Shortcut, on_press: impl Fn() + Send + 'static) -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("escenaria-hotkey".into())
            .spawn(move || {
                // SAFETY: sin ventana, el aviso llega a la cola de este hilo.
                let registered =
                    unsafe { RegisterHotKey(None, HOTKEY_ID, modifiers(shortcut), u32::from(shortcut.key)) };
                if let Err(e) = registered {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
                // SAFETY: sólo consulta el identificador del hilo.
                let _ = ready_tx.send(Ok(unsafe { GetCurrentThreadId() }));
                pump(on_press);
                // SAFETY: lo registró este mismo hilo.
                if let Err(e) = unsafe { UnregisterHotKey(None, HOTKEY_ID) } {
                    log::warn!("No se pudo liberar el atajo global: {e}");
                }
            })
            .map_err(|e| e.to_string())?;
        let thread_id = ready_rx.recv().map_err(|_| "el hilo del atajo terminó sin registrarlo".to_string())??;
        Ok(Self { thread_id, thread: Some(thread) })
    }
}

impl Drop for GlobalHotkey {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        // SAFETY: el hilo sigue vivo (tiene cola de mensajes desde `RegisterHotKey`).
        match unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) } {
            Ok(()) => {
                let _ = thread.join();
            }
            // Sin poder avisarle no se le espera: bloquearía la app.
            Err(e) => log::warn!("No se pudo parar el hilo del atajo global: {e}"),
        }
    }
}

fn modifiers(shortcut: Shortcut) -> HOT_KEY_MODIFIERS {
    [(shortcut.ctrl, MOD_CONTROL), (shortcut.shift, MOD_SHIFT), (shortcut.alt, MOD_ALT)]
        .into_iter()
        .filter(|(on, _)| *on)
        // Mantener la combinación pulsada cuenta como una sola vez.
        .fold(MOD_NOREPEAT, |all, (_, modifier)| all | modifier)
}

fn pump(on_press: impl Fn()) {
    let mut msg = MSG::default();
    // SAFETY: `msg` es válido para escritura. 0 es WM_QUIT y -1, un error.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if msg.message == WM_HOTKEY {
            on_press();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_is_exclusive_until_released() {
        // F24 con los tres modificadores: nadie la usa.
        let shortcut = Shortcut::parse("Ctrl+Shift+Alt+F24").unwrap();
        let first = match GlobalHotkey::register(shortcut, || {}) {
            Ok(first) => first,
            // Sesión sin escritorio interactivo (CI).
            Err(e) => return eprintln!("sin atajos globales: {e}"),
        };
        assert!(GlobalHotkey::register(shortcut, || {}).is_err(), "ya está en uso");
        drop(first);
        assert!(GlobalHotkey::register(shortcut, || {}).is_ok(), "al soltarlo queda libre");
    }
}
