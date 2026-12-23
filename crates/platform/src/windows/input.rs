//! Botones extra del ratón capturados en todo el sistema, también con la app en
//! segundo plano (en directo se está en el editor o en el navegador).
//!
//! Un hook `WH_MOUSE_LL` se queda con las pulsaciones de los botones asignados:
//! si sólo escuchara (Raw Input), el navegador también iría atrás o adelante.
//! Windows no pide permiso para instalarlo.
//!
//! Los botones se numeran así en la configuración: rueda 2, lateral trasero 3 y
//! lateral delantero 4. Los principales nunca se capturan.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW, WH_MOUSE_LL,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP, XBUTTON1, XBUTTON2,
};

/// Primer botón que se puede asignar (la rueda). Los anteriores son los principales.
pub const FIRST_EXTRA_BUTTON: i64 = 2;
const MIDDLE_BUTTON: i64 = 2;
const BACK_BUTTON: i64 = 3;
const FORWARD_BUTTON: i64 = 4;

/// Captura de los botones extra del ratón. El hilo del hook vive lo que la app:
/// sin botones asignados (ni aprendiendo) deja pasar todas las pulsaciones.
pub struct MouseButtonHook {
    state: &'static State,
}

/// El procedimiento del hook no recibe contexto: el estado es único por proceso.
static STATE: OnceLock<State> = OnceLock::new();

struct State {
    /// Bit `n`: el botón `n` se captura.
    buttons: AtomicU64,
    /// Se captura el siguiente botón extra que se pulse, sea cual sea.
    learning: AtomicBool,
    /// Sólo lo llama el hilo del hook; el `Mutex` lo hace compartible.
    on_press: Mutex<Box<dyn Fn(i64) + Send>>,
}

impl MouseButtonHook {
    /// `on_press` recibe el número de cada pulsación capturada, en el hilo del
    /// hook: debe volver enseguida o Windows salta el hook (y acaba quitándolo).
    /// Sólo hay un hook por proceso: una segunda llamada reutiliza el primero.
    pub fn start(on_press: impl Fn(i64) + Send + 'static) -> Self {
        let mut first = false;
        let state = STATE.get_or_init(|| {
            first = true;
            State {
                buttons: AtomicU64::new(0),
                learning: AtomicBool::new(false),
                on_press: Mutex::new(Box::new(on_press)),
            }
        });
        if !first {
            log::warn!("El hook del ratón ya estaba activo: se reutiliza");
            return Self { state };
        }
        let spawned = std::thread::Builder::new().name("escenaria-mouse".into()).spawn(run);
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo del ratón: {e}");
        }
        Self { state }
    }

    /// Botones que se capturan. Los principales y los que no caben en la
    /// máscara se ignoran.
    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        let mask = buttons
            .into_iter()
            .filter(|b| (FIRST_EXTRA_BUTTON..64).contains(b))
            .fold(0u64, |mask, b| mask | 1 << b);
        self.state.buttons.store(mask, Ordering::Relaxed);
    }

    /// Mientras aprende, cualquier botón extra se captura y se notifica.
    pub fn set_learning(&self, on: bool) {
        self.state.learning.store(on, Ordering::Relaxed);
    }
}

impl State {
    fn captures(&self, button: i64) -> bool {
        self.learning.load(Ordering::Relaxed) || self.buttons.load(Ordering::Relaxed) & 1 << button != 0
    }

    /// Decide si el evento se queda en Escenaria, y avisa si es una pulsación.
    fn handle(&self, message: u32, mouse_data: u32) -> bool {
        let Some((button, pressed)) = extra_button(message, mouse_data) else {
            return false;
        };
        if !self.captures(button) {
            return false;
        }
        if pressed && let Ok(on_press) = self.on_press.lock() {
            on_press(button);
        }
        // Ni la pulsación ni su soltar llegan a otras apps.
        true
    }
}

/// Botón extra y si se pulsa o se suelta.
fn extra_button(message: u32, mouse_data: u32) -> Option<(i64, bool)> {
    let side = || match (mouse_data >> 16) as u16 {
        XBUTTON1 => Some(BACK_BUTTON),
        XBUTTON2 => Some(FORWARD_BUTTON),
        _ => None,
    };
    match message {
        WM_MBUTTONDOWN => Some((MIDDLE_BUTTON, true)),
        WM_MBUTTONUP => Some((MIDDLE_BUTTON, false)),
        WM_XBUTTONDOWN => side().map(|b| (b, true)),
        WM_XBUTTONUP => side().map(|b| (b, false)),
        _ => None,
    }
}

/// Instala el hook y bombea mensajes: Windows llama al hook desde este bucle.
fn run() {
    // SAFETY: `GetModuleHandleW(None)` sólo consulta el módulo del ejecutable.
    let module = unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
    // SAFETY: `hook_proc` cumple el contrato de `HOOKPROC` y vive lo que el
    // proceso; el hook se instala para todo el escritorio (hilo 0).
    if let Err(e) = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), module, 0) } {
        log::warn!("No se pudo instalar el hook del ratón: {e}");
        return;
    }
    let mut msg = MSG::default();
    // SAFETY: `msg` es válido para escritura; el bucle termina con WM_QUIT o error.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        // SAFETY: `msg` lo acaba de rellenar `GetMessageW`.
        unsafe { DispatchMessageW(&msg) };
    }
}

/// SAFETY: Windows la llama en el hilo de `run`; con `HC_ACTION`, `lparam`
/// apunta a un `MSLLHOOKSTRUCT` válido mientras dure la llamada.
unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let swallow = code == HC_ACTION as i32
        && catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: ver el comentario de la función.
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            STATE.get().is_some_and(|state| state.handle(wparam.0 as u32, info.mouseData))
        }))
        .unwrap_or(false);
    if swallow {
        return LRESULT(1);
    }
    // SAFETY: se reenvían los argumentos tal como llegaron.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(buttons: u64, learning: bool) -> (State, std::sync::Arc<Mutex<Vec<i64>>>) {
        let pressed = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = pressed.clone();
        let state = State {
            buttons: AtomicU64::new(buttons),
            learning: AtomicBool::new(learning),
            on_press: Mutex::new(Box::new(move |b| sink.lock().unwrap().push(b))),
        };
        (state, pressed)
    }

    fn side_data(xbutton: u16) -> u32 {
        u32::from(xbutton) << 16
    }

    #[test]
    fn numbers_the_extra_buttons() {
        assert_eq!(extra_button(WM_MBUTTONDOWN, 0), Some((2, true)));
        assert_eq!(extra_button(WM_XBUTTONDOWN, side_data(XBUTTON1)), Some((3, true)));
        assert_eq!(extra_button(WM_XBUTTONUP, side_data(XBUTTON2)), Some((4, false)));
        assert_eq!(extra_button(WM_XBUTTONDOWN, side_data(7)), None);
        assert_eq!(extra_button(windows::Win32::UI::WindowsAndMessaging::WM_LBUTTONDOWN, 0), None);
    }

    #[test]
    fn swallows_only_assigned_buttons_and_reports_presses() {
        let (state, pressed) = state(1 << BACK_BUTTON, false);
        assert!(state.handle(WM_XBUTTONDOWN, side_data(XBUTTON1)));
        assert!(state.handle(WM_XBUTTONUP, side_data(XBUTTON1)));
        assert!(!state.handle(WM_XBUTTONDOWN, side_data(XBUTTON2)));
        assert!(!state.handle(WM_MBUTTONDOWN, 0));
        assert_eq!(*pressed.lock().unwrap(), vec![BACK_BUTTON]);
    }

    #[test]
    fn learning_captures_any_extra_button() {
        let (state, pressed) = state(0, true);
        assert!(state.handle(WM_MBUTTONDOWN, 0));
        assert!(state.handle(WM_XBUTTONDOWN, side_data(XBUTTON2)));
        assert_eq!(*pressed.lock().unwrap(), vec![MIDDLE_BUTTON, FORWARD_BUTTON]);
    }
}

