//! Pantallas conectadas (Windows).
//!
//! El identificador de una pantalla es el número de su dispositivo GDI
//! (`\\.\DISPLAY3` → 3): estable mientras siga en la misma salida, a
//! diferencia de los `HMONITOR`, que cambian al reconectar.

use super::from_wide;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::core::{BOOL, HSTRING};

const DEVICE_PREFIX: &str = r"\\.\DISPLAY";

/// Monitor activo: identificador y su `HMONITOR` actual.
pub(crate) struct Monitor {
    pub id: u32,

    pub handle: HMONITOR,
}

/// Monitores activos, en el orden del sistema (el principal no va
/// necesariamente primero).
pub(crate) fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn collect(handle: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` es el `&mut Vec<HMONITOR>` que pasa `monitors`, vivo durante la enumeración.
        let handles = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        handles.push(handle);
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: el callback sólo usa `handles`, que sobrevive a la llamada síncrona.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut handles as *mut _ as isize)) };
    handles.into_iter().filter_map(|handle| Some(Monitor { id: display_number(&device_name(handle)?)?, handle })).collect()
}

fn device_name(handle: HMONITOR) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` es un MONITORINFOEXW con `cbSize` puesto, como pide la API.
    unsafe { GetMonitorInfoW(handle, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) }.as_bool().then(|| from_wide(&info.szDevice))
}

fn display_number(device: &str) -> Option<u32> {
    device.strip_prefix(DEVICE_PREFIX)?.parse().ok()
}

/// Identificadores de las pantallas activas.
pub fn active_displays() -> Vec<u32> {
    monitors().into_iter().map(|monitor| monitor.id).collect()
}

/// Identificador estable de una pantalla: su dispositivo GDI.
pub fn display_uuid(id: u32) -> String {
    format!("{DEVICE_PREFIX}{id}")
}

/// Resolución en píxeles físicos del modo actual (no depende del escalado).
pub fn display_pixels(id: u32) -> Option<(u32, u32)> {
    let device = HSTRING::from(display_uuid(id));
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: nombre terminado en NUL y DEVMODEW local con `dmSize` puesto.
    if !unsafe { EnumDisplaySettingsW(&device, ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool() {
        return None;
    }
    (mode.dmPelsWidth > 0 && mode.dmPelsHeight > 0).then_some((mode.dmPelsWidth, mode.dmPelsHeight))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_numbers_come_from_the_gdi_device() {
        assert_eq!(display_number(r"\\.\DISPLAY3"), Some(3));
        assert_eq!(display_number("DISPLAY3"), None);
        assert_eq!(display_uuid(12), r"\\.\DISPLAY12");
    }

    #[test]
    fn lists_connected_displays_with_their_resolution() {
        let ids = active_displays();
        assert!(!ids.is_empty(), "sin pantallas");
        for id in ids {
            let (w, h) = display_pixels(id).expect("resolución");
            assert!(w > 0 && h > 0);
        }
    }
}
