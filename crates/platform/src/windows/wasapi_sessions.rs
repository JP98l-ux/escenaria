//! Programas con una sesión de audio abierta en alguna salida: los que el
//! mezclador de volumen de Windows muestra. Sirve para elegir qué se capta.

use super::process::{ProcessEntry, app_of, processes};
use super::{Com, enumerator};
use windows::Win32::Media::Audio::{
    AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2, IMMDevice, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::core::Interface;

/// Ejecutables con audio abierto (p. ej. `Discord.exe`), sin repetir y en orden
/// alfabético. No incluye este programa ni los sonidos del sistema.
pub fn apps_with_audio() -> Vec<String> {
    let _com = Com::init();
    let listed = session_pids().and_then(|pids| Ok((pids, processes()?)));
    match listed {
        Ok((pids, processes)) => app_names(&processes, &pids, std::process::id()),
        Err(e) => {
            log::warn!("No se pudieron listar los programas con audio: {e}");
            Vec::new()
        }
    }
}

fn app_names(processes: &[ProcessEntry], pids: &[u32], own_pid: u32) -> Vec<String> {
    let mut names: Vec<String> = pids
        .iter()
        .filter_map(|pid| app_of(processes, *pid))
        .filter(|(pid, _)| *pid != own_pid)
        .map(|(_, name)| name.to_string())
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// Procesos con sesión en cualquier salida activa: un programa puede sonar por
/// una que no es la predeterminada (Discord por los auriculares, por ejemplo).
fn session_pids() -> windows::core::Result<Vec<u32>> {
    // SAFETY: enumerador válido; flujo y máscara constantes.
    let devices = unsafe { enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
    // SAFETY: colección válida.
    let count = unsafe { devices.GetCount()? };
    let mut pids = Vec::new();
    for i in 0..count {
        // SAFETY: índice dentro de `count`.
        let sessions = unsafe { devices.Item(i) }.and_then(|device| device_session_pids(&device));
        match sessions {
            Ok(found) => pids.extend(found),
            // Una salida que se acaba de desconectar no impide leer las demás.
            Err(e) => log::debug!("Salida de audio sin sesiones legibles: {e}"),
        }
    }
    Ok(pids)
}

fn device_session_pids(device: &IMMDevice) -> windows::core::Result<Vec<u32>> {
    // SAFETY: dispositivo válido; sin parámetros de activación.
    let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None)? };
    // SAFETY: gestor válido.
    let sessions = unsafe { manager.GetSessionEnumerator()? };
    // SAFETY: enumerador válido.
    let count = unsafe { sessions.GetCount()? };
    let mut pids = Vec::new();
    for i in 0..count {
        // SAFETY: índice dentro de `count`.
        let Ok(session) = (unsafe { sessions.GetSession(i) }) else { continue };
        // SAFETY: sesión válida.
        if unsafe { session.GetState() }.is_ok_and(|state| state == AudioSessionStateExpired) {
            continue;
        }
        let Ok(session) = session.cast::<IAudioSessionControl2>() else { continue };
        // SAFETY: ídem. Los sonidos del sistema dan el proceso 0.
        if let Ok(pid) = unsafe { session.GetProcessId() }
            && pid != 0
        {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, parent: u32, name: &str) -> ProcessEntry {
        (pid, parent, name.to_string())
    }

    #[test]
    fn names_are_unique_sorted_and_leave_this_app_out() {
        let list = [
            entry(10, 1, "Escenaria.exe"),
            entry(11, 10, "msedgewebview2.exe"),
            entry(20, 1, "Spotify.exe"),
            entry(21, 20, "spotify.exe"),
            entry(30, 1, "Discord.exe"),
        ];
        // El 11 es una página de Escenaria y el 99 acaba de cerrarse.
        assert_eq!(app_names(&list, &[20, 21, 30, 10, 11, 99], 10), ["Discord.exe", "Spotify.exe"]);
    }

    #[test]
    fn lists_real_sessions() {
        assert!(apps_with_audio().iter().all(|name| !name.is_empty()));
    }
}
