//! Captura del teclado de macros con Raw Input: sin driver ni hook, así que
//! no lo bloquean los anticheat. Las teclas sólo se observan, y llegan con la
//! ruta del dispositivo que las envió (cada teclado tiene la suya).

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, OnceLock, PoisonError};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
    MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDI_DEVICENAME, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, WINDOW_EX_STYLE, WM_INPUT,
    WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::w;

use super::{KeyCode, KeyDirection, KeyRouter, KeyboardEvent, RawKey, Shortcut};

pub const SUPPORTED: bool = true;

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_KEYBOARD: u16 = 0x06;
const RI_KEY_BREAK: u16 = 0x01;
const RI_KEY_E0: u16 = 0x02;
/// Virtual-key de las teclas «falsas» (el Shift fantasma de algunas extendidas).
const VK_FAKE: u16 = 0xFF;

/// Captura del teclado de macros. El hilo vive lo que la app: sin teclado
/// elegido (ni eligiendo) descarta todas las pulsaciones.
pub struct MacroKeyboard {
    state: &'static State,
}

/// El procedimiento de ventana no recibe contexto: el estado es único por proceso.
static STATE: OnceLock<State> = OnceLock::new();

struct State {
    router: Mutex<KeyRouter>,
    /// Ruta de cada dispositivo por su handle (el handle cambia entre reinicios; la ruta no).
    device_names: Mutex<HashMap<isize, String>>,
    /// Sólo lo llama el hilo de captura; el `Mutex` lo hace compartible.
    on_event: Mutex<Box<dyn Fn(KeyboardEvent) + Send>>,
}

impl MacroKeyboard {
    /// `on_event` se llama en el hilo de captura: debe volver enseguida.
    /// Sólo hay una captura por proceso: una segunda llamada reutiliza la primera.
    pub fn start(on_event: impl Fn(KeyboardEvent) + Send + 'static) -> Self {
        let mut first = false;
        let state = STATE.get_or_init(|| {
            first = true;
            State {
                router: Mutex::new(KeyRouter::new()),
                device_names: Mutex::new(HashMap::new()),
                on_event: Mutex::new(Box::new(on_event)),
            }
        });
        if !first {
            log::warn!("La captura del teclado de macros ya estaba activa: se reutiliza");
            return Self { state };
        }
        let spawned = std::thread::Builder::new().name("escenaria-macro-keys".into()).spawn(run);
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo del teclado de macros: {e}");
        }
        Self { state }
    }

    /// Teclado cuyas teclas son macros (`None`: ninguno).
    pub fn set_device(&self, device: Option<String>) {
        self.state.router().set_device(device);
    }

    /// La próxima tecla de cualquier teclado lo elige como teclado de macros.
    pub fn select_next(&self) {
        self.state.router().select_next();
    }
}

impl State {
    fn router(&self) -> std::sync::MutexGuard<'_, KeyRouter> {
        self.router.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn handle(&self, device: HANDLE, code: KeyCode, direction: KeyDirection) {
        let mut names = self.device_names.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(device) = cached_device_name(&mut names, device) else {
            return;
        };
        let event = self.router().handle(RawKey { device, code, direction });
        if let Some(event) = event
            && let Ok(on_event) = self.on_event.lock()
        {
            on_event(event);
        }
    }
}

/// Crea la ventana oculta, registra Raw Input y bombea mensajes.
fn run() {
    let hwnd = match create_hidden_window() {
        Ok(hwnd) => hwnd,
        Err(e) => {
            log::warn!("No se pudo crear la ventana del teclado de macros: {e}");
            return;
        }
    };
    let device = RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_KEYBOARD,
        // Recibe las teclas aunque la ventana (nunca visible) no tenga el foco.
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    // SAFETY: `device` es un RAWINPUTDEVICE válido y el tamaño es el de su tipo.
    if let Err(e) = unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) } {
        log::warn!("No se pudo registrar el teclado de macros: {e}");
        return;
    }
    let mut msg = MSG::default();
    // SAFETY: `msg` es válido para escritura; el bucle termina con WM_QUIT o error.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        // SAFETY: `msg` lo acaba de rellenar `GetMessageW`.
        unsafe { DispatchMessageW(&msg) };
    }
}

fn create_hidden_window() -> windows::core::Result<HWND> {
    let class_name = w!("EscenariaMacroKeyboard");
    // SAFETY: `GetModuleHandleW(None)` sólo consulta el módulo del ejecutable.
    let instance = unsafe { GetModuleHandleW(None) }?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: `class` apunta a datos estáticos válidos y `window_proc` vive lo que el proceso.
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    // Ventana normal que nunca se muestra: RIDEV_INPUTSINK no funciona con
    // ventanas sólo de mensajes (HWND_MESSAGE).
    // SAFETY: la clase acaba de registrarse; sin padre, menú ni parámetros.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            w!(""),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

/// SAFETY: Windows la llama en el hilo de `run` con los argumentos de un mensaje.
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_INPUT {
        // Un pánico no puede cruzar el marco de C: se registra y se ignora la tecla.
        let _ = catch_unwind(AssertUnwindSafe(|| handle_raw_input(HRAWINPUT(lparam.0 as *mut c_void))));
    }
    // WM_INPUT también pasa por DefWindowProc, que libera el búfer.
    // SAFETY: se reenvían los argumentos tal como llegaron.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn handle_raw_input(handle: HRAWINPUT) {
    let Some(input) = read_raw_input(handle) else {
        return;
    };
    if input.header.dwType != RIM_TYPEKEYBOARD.0 {
        return;
    }
    // SAFETY: con dwType == RIM_TYPEKEYBOARD la unión contiene `keyboard`.
    let keyboard = unsafe { input.data.keyboard };
    if keyboard.VKey == VK_FAKE {
        return;
    }
    let code = KeyCode { scan_code: keyboard.MakeCode, extended: keyboard.Flags & RI_KEY_E0 != 0 };
    let direction = if keyboard.Flags & RI_KEY_BREAK != 0 { KeyDirection::Up } else { KeyDirection::Down };
    if let Some(state) = STATE.get() {
        state.handle(input.header.hDevice, code, direction);
    }
}

fn read_raw_input(handle: HRAWINPUT) -> Option<RAWINPUT> {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `input` tiene `size` bytes escribibles; un teclado cabe en RAWINPUT.
    let copied = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some(&mut input as *mut RAWINPUT as *mut c_void),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied == u32::MAX {
        log::warn!("GetRawInputData falló: {}", windows::core::Error::from_thread());
        return None;
    }
    Some(input)
}

fn cached_device_name(cache: &mut HashMap<isize, String>, device: HANDLE) -> Option<&str> {
    use std::collections::hash_map::Entry;
    match cache.entry(device.0 as isize) {
        Entry::Occupied(entry) => Some(entry.into_mut().as_str()),
        Entry::Vacant(entry) => Some(entry.insert(query_device_name(device)?).as_str()),
    }
}

/// Ruta del dispositivo, estable entre reinicios.
fn query_device_name(device: HANDLE) -> Option<String> {
    let mut chars = 0u32;
    // SAFETY: sin búfer, sólo pide el tamaño en `chars`.
    unsafe { GetRawInputDeviceInfoW(Some(device), RIDI_DEVICENAME, None, &mut chars) };
    if chars == 0 {
        // Las teclas simuladas (SendInput) no tienen dispositivo.
        return None;
    }
    let mut buffer = vec![0u16; chars as usize];
    // SAFETY: `buffer` tiene `chars` caracteres, el tamaño que pidió Windows.
    let written = unsafe {
        GetRawInputDeviceInfoW(Some(device), RIDI_DEVICENAME, Some(buffer.as_mut_ptr() as *mut c_void), &mut chars)
    };
    if written == u32::MAX {
        log::warn!("No se pudo leer el nombre del teclado: {}", windows::core::Error::from_thread());
        return None;
    }
    Some(crate::windows::from_wide(&buffer))
}

/// Nombre de la tecla en el idioma de Windows (p. ej. «Num 1»).
pub fn key_name(code: KeyCode) -> String {
    const SCAN_CODE_SHIFT: i32 = 16;
    const EXTENDED_BIT: i32 = 1 << 24;
    let mut lparam = i32::from(code.scan_code) << SCAN_CODE_SHIFT;
    if code.extended {
        lparam |= EXTENDED_BIT;
    }
    let mut buffer = [0u16; 64];
    // SAFETY: `buffer` es escribible y Windows no pasa de su longitud.
    let len = unsafe { GetKeyNameTextW(lparam, &mut buffer) };
    if len <= 0 {
        return super::fallback_key_name(code);
    }
    String::from_utf16_lossy(&buffer[..len as usize])
}

/// Pulsa y suelta el atajo en la app que tenga el foco.
pub fn send_shortcut(shortcut: Shortcut) -> Result<(), String> {
    let modifiers: Vec<u16> = [(shortcut.ctrl, VK_CONTROL), (shortcut.shift, VK_SHIFT), (shortcut.alt, VK_MENU)]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, vk)| vk.0)
        .collect();
    let mut inputs: Vec<INPUT> = modifiers.iter().map(|&vk| key_input(vk, false)).collect();
    inputs.push(key_input(shortcut.key, false));
    inputs.push(key_input(shortcut.key, true));
    inputs.extend(modifiers.iter().rev().map(|&vk| key_input(vk, true)));
    // SAFETY: `inputs` son INPUT de teclado bien formados y el tamaño es el de su tipo.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(windows::core::Error::from_thread().to_string());
    }
    Ok(())
}

fn key_input(virtual_key: u16, key_up: bool) -> INPUT {
    // Algunas apps (Discord, entre ellas) leen el scan code y no sólo el virtual-key.
    // SAFETY: sólo traduce un número; no toca memoria.
    let scan_code = unsafe { MapVirtualKeyW(u32::from(virtual_key), MAPVK_VK_TO_VSC) } as u16;
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(virtual_key),
                wScan: scan_code,
                dwFlags: if key_up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
