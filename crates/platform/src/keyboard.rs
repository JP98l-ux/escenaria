//! Teclado de macros: un segundo teclado (un keypad, por ejemplo) cuyas teclas
//! lanzan acciones de Escenaria aunque la app esté en segundo plano.
//!
//! Las teclas se identifican por scan code, que no depende de la distribución
//! del teclado ni de Bloq Num. Sólo se observan: también llegan a la app que
//! tenga el foco. Tipos y lógica comunes aquí; la captura, en
//! `windows/keyboard.rs`.

use std::collections::HashSet;
use std::fmt;

#[path = "windows/keyboard.rs"]
mod imp;

pub use imp::{MacroKeyboard, SUPPORTED, key_name, send_shortcut};

/// Una tecla física.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyCode {
    pub scan_code: u16,
    /// Prefijo E0: distingue, p. ej., el Intro del teclado numérico del principal.
    pub extended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyboardEvent {
    /// Se eligió el teclado de macros: ruta estable del dispositivo.
    Selected { device: String },
    /// Tecla pulsada en el teclado de macros (sin la autorrepetición).
    Pressed(KeyCode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyDirection {
    Down,
    Up,
}

/// Pulsación tal como llega del sistema.
#[derive(Clone, Copy, Debug)]
struct RawKey<'a> {
    device: &'a str,
    code: KeyCode,
    direction: KeyDirection,
}

#[derive(Debug)]
enum Mode {
    /// Sin teclado elegido: se ignora todo.
    Idle,
    /// La próxima tecla de cualquier teclado lo elige.
    Selecting,
    Listening { device: String },
}

/// Deja pasar sólo el teclado de macros y quita la autorrepetición que el
/// sistema genera al mantener una tecla.
#[derive(Debug)]
struct KeyRouter {
    mode: Mode,
    held: HashSet<KeyCode>,
}

impl KeyRouter {
    fn new() -> Self {
        Self { mode: Mode::Idle, held: HashSet::new() }
    }

    fn set_device(&mut self, device: Option<String>) {
        self.mode = match device {
            Some(device) => Mode::Listening { device },
            None => Mode::Idle,
        };
        self.held.clear();
    }

    fn select_next(&mut self) {
        self.mode = Mode::Selecting;
        self.held.clear();
    }

    fn handle(&mut self, key: RawKey<'_>) -> Option<KeyboardEvent> {
        match &self.mode {
            Mode::Idle => None,
            Mode::Selecting => self.select(key),
            Mode::Listening { device } if device == key.device => self.track(key),
            Mode::Listening { .. } => None,
        }
    }

    fn select(&mut self, key: RawKey<'_>) -> Option<KeyboardEvent> {
        if key.direction != KeyDirection::Down {
            return None;
        }
        // La tecla con la que se elige queda sostenida: su autorrepetición no
        // debe lanzar una macro.
        self.held.insert(key.code);
        self.mode = Mode::Listening { device: key.device.to_owned() };
        Some(KeyboardEvent::Selected { device: key.device.to_owned() })
    }

    fn track(&mut self, key: RawKey<'_>) -> Option<KeyboardEvent> {
        match key.direction {
            KeyDirection::Up => {
                self.held.remove(&key.code);
                None
            }
            KeyDirection::Down if self.held.insert(key.code) => Some(KeyboardEvent::Pressed(key.code)),
            KeyDirection::Down => None,
        }
    }
}

/// Nombre de reserva cuando el sistema no sabe nombrar la tecla.
fn fallback_key_name(code: KeyCode) -> String {
    format!("0x{:02X}", code.scan_code)
}

const VK_F1: u16 = 0x70;
const MAX_FUNCTION_KEY: u16 = 24;

/// Combinación que se envía a la app con el foco: modificadores y una tecla
/// (letra, dígito o F1…F24), p. ej. «Ctrl+Shift+F13» para silenciarse en Discord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    /// Virtual-key de Windows.
    pub key: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutError {
    Empty,
    UnknownKey(String),
    /// Hace falta exactamente una tecla además de Ctrl, Shift y Alt.
    KeyCount,
}

impl fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("el atajo está vacío"),
            Self::UnknownKey(key) => write!(f, "tecla desconocida en el atajo: {key}"),
            Self::KeyCount => f.write_str("el atajo debe tener una sola tecla además de Ctrl, Shift y Alt"),
        }
    }
}

impl std::error::Error for ShortcutError {}

impl Shortcut {
    pub fn parse(text: &str) -> Result<Self, ShortcutError> {
        if text.trim().is_empty() {
            return Err(ShortcutError::Empty);
        }
        let mut shortcut = Self { ctrl: false, shift: false, alt: false, key: 0 };
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => shortcut.ctrl = true,
                "shift" => shortcut.shift = true,
                "alt" => shortcut.alt = true,
                _ if key.is_some() => return Err(ShortcutError::KeyCount),
                _ => key = Some(parse_key(part)?),
            }
        }
        shortcut.key = key.ok_or(ShortcutError::KeyCount)?;
        Ok(shortcut)
    }
}

fn parse_key(name: &str) -> Result<u16, ShortcutError> {
    let upper = name.to_ascii_uppercase();
    if let Some(number) = upper.strip_prefix('F').and_then(|n| n.parse::<u16>().ok())
        && (1..=MAX_FUNCTION_KEY).contains(&number)
    {
        return Ok(VK_F1 + number - 1);
    }
    // Los virtual-key de letras y dígitos coinciden con su ASCII en mayúscula.
    match upper.as_bytes() {
        [c] if c.is_ascii_alphanumeric() => Ok(u16::from(*c)),
        _ => Err(ShortcutError::UnknownKey(name.to_owned())),
    }
}

impl fmt::Display for Shortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, label) in [(self.ctrl, "Ctrl+"), (self.shift, "Shift+"), (self.alt, "Alt+")] {
            if on {
                f.write_str(label)?;
            }
        }
        match self.key {
            key if (VK_F1..VK_F1 + MAX_FUNCTION_KEY).contains(&key) => write!(f, "F{}", key - VK_F1 + 1),
            key => match char::from_u32(u32::from(key)) {
                Some(c) => write!(f, "{c}"),
                None => write!(f, "0x{key:02X}"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACRO_PAD: &str = r"\\?\HID#VID_1111&PID_2222";
    const MAIN_KEYBOARD: &str = r"\\?\HID#VID_3333&PID_4444";
    const NUMPAD_1: KeyCode = KeyCode { scan_code: 0x4F, extended: false };

    fn key(device: &str, direction: KeyDirection) -> RawKey<'_> {
        RawKey { device, code: NUMPAD_1, direction }
    }

    fn listening(device: &str) -> KeyRouter {
        let mut router = KeyRouter::new();
        router.set_device(Some(device.into()));
        router
    }

    #[test]
    fn ignores_everything_without_a_keyboard() {
        let mut router = KeyRouter::new();
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Down)), None);
    }

    #[test]
    fn ignores_other_keyboards() {
        let mut router = listening(MACRO_PAD);
        assert_eq!(router.handle(key(MAIN_KEYBOARD, KeyDirection::Down)), None);
    }

    #[test]
    fn fires_once_per_press_ignoring_autorepeat() {
        let mut router = listening(MACRO_PAD);
        let pressed = Some(KeyboardEvent::Pressed(NUMPAD_1));
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Down)), pressed);
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Down)), None);
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Up)), None);
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Down)), pressed);
    }

    #[test]
    fn selection_picks_the_first_keyboard_and_skips_its_repeat() {
        let mut router = listening(MAIN_KEYBOARD);
        router.select_next();
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Up)), None);
        assert_eq!(
            router.handle(key(MACRO_PAD, KeyDirection::Down)),
            Some(KeyboardEvent::Selected { device: MACRO_PAD.into() })
        );
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Down)), None);
        assert_eq!(router.handle(key(MAIN_KEYBOARD, KeyDirection::Down)), None);
        router.handle(key(MACRO_PAD, KeyDirection::Up));
        assert_eq!(router.handle(key(MACRO_PAD, KeyDirection::Down)), Some(KeyboardEvent::Pressed(NUMPAD_1)));
    }

    #[test]
    fn parses_shortcuts_and_roundtrips() {
        let discord = Shortcut::parse("Ctrl+Shift+F13").unwrap();
        assert_eq!(discord, Shortcut { ctrl: true, shift: true, alt: false, key: 0x7C });
        let shortcut = Shortcut::parse(" ctrl + alt + m ").unwrap();
        assert_eq!(shortcut.to_string(), "Ctrl+Alt+M");
        assert_eq!(Shortcut::parse(&shortcut.to_string()), Ok(shortcut));
    }

    #[test]
    fn rejects_invalid_shortcuts() {
        assert_eq!(Shortcut::parse(" "), Err(ShortcutError::Empty));
        assert_eq!(Shortcut::parse("Ctrl+Shift"), Err(ShortcutError::KeyCount));
        assert_eq!(Shortcut::parse("A+B"), Err(ShortcutError::KeyCount));
        assert_eq!(Shortcut::parse("Ctrl+F25"), Err(ShortcutError::UnknownKey("F25".into())));
        assert_eq!(Shortcut::parse("Ctrl+Enter"), Err(ShortcutError::UnknownKey("Enter".into())));
    }
}
