//! Captura por proceso (WASAPI «process loopback», Windows 10 2004+): lo que
//! suena por un programa y sus procesos hijos, o todo lo demás. No depende de
//! la salida: sigue al programa aunque cambie el dispositivo predeterminado.

use std::mem::ManuallyDrop;
use std::sync::{Mutex, mpsc};
use std::time::Duration;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioClient,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

/// Lo más que se espera a que Windows active la captura.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Qué parte del audio del sistema se capta respecto al programa.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessAudio {
    /// Sólo lo que suena por el programa (y sus hijos).
    Only,
    /// Todo lo que suena menos el programa (y sus hijos).
    AllBut,
}

/// Proceso raíz del programa `exe` (p. ej. `Spotify.exe`, sin distinguir
/// mayúsculas), si está abierto: el que no tiene por padre otro igual. Su
/// árbol incluye los procesos hijos que reproducen el audio.
pub fn find_app(exe: &str) -> Option<u32> {
    let processes = processes().map_err(|e| log::warn!("No se pudo listar los procesos: {e}")).ok()?;
    root_process(&processes, exe)
}

/// Dónde está un programa de los que se captan a la vez.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppProcess {
    Closed,
    /// Su proceso raíz.
    Open(u32),
    /// Lo abrió otro programa de la lista (Steam a un juego, por ejemplo): la
    /// captura del otro ya lo incluye y captarlo aparte lo duplicaría.
    Inside,
}

/// Busca varios programas con una sola lista de procesos. Cada uno lleva el
/// proceso que ya se captaba: si sigue abierto se conserva, aunque haya otra
/// copia del programa. `None` si no se pudo leer la lista.
pub fn find_apps(apps: &[(&str, Option<u32>)]) -> Option<Vec<AppProcess>> {
    let processes = processes().map_err(|e| log::warn!("No se pudo listar los procesos: {e}")).ok()?;
    Some(locate_apps(&processes, apps))
}

fn locate_apps(processes: &[ProcessEntry], apps: &[(&str, Option<u32>)]) -> Vec<AppProcess> {
    let is_open = |pid: u32, exe: &str| processes.iter().any(|(p, _, name)| *p == pid && name.eq_ignore_ascii_case(exe));
    let pids: Vec<Option<u32>> = apps
        .iter()
        .map(|(exe, current)| current.filter(|pid| is_open(*pid, exe)).or_else(|| root_process(processes, exe)))
        .collect();
    pids.iter()
        .map(|pid| match pid {
            None => AppProcess::Closed,
            Some(pid) if ancestors(processes, *pid).any(|parent| pids.contains(&Some(parent))) => AppProcess::Inside,
            Some(pid) => AppProcess::Open(*pid),
        })
        .collect()
}

/// Tope al subir por el árbol: Windows reutiliza los pid y un padre ya cerrado
/// puede formar un ciclo.
const MAX_TREE_DEPTH: usize = 32;

/// Procesos por encima de `pid`, del más cercano al más lejano (sin él mismo).
fn ancestors(processes: &[ProcessEntry], pid: u32) -> impl Iterator<Item = u32> {
    let parent = |pid: u32| processes.iter().find(|(p, ..)| *p == pid).map(|(_, parent, _)| *parent);
    std::iter::successors(parent(pid), move |pid| parent(*pid)).take(MAX_TREE_DEPTH).take_while(move |parent| *parent != pid)
}

/// Motor web compartido: su audio es del programa que lo abrió (WhatsApp, Teams…).
const WEBVIEW_EXE: &str = "msedgewebview2.exe";

/// El programa al que pertenece `pid`, con su proceso.
pub(super) fn app_of(processes: &[ProcessEntry], pid: u32) -> Option<(u32, &str)> {
    let entry = |pid: u32| processes.iter().find(|(p, ..)| *p == pid).map(|(pid, _, name)| (*pid, name.as_str()));
    std::iter::once(pid)
        .chain(ancestors(processes, pid))
        .filter_map(entry)
        .find(|(_, name)| !name.eq_ignore_ascii_case(WEBVIEW_EXE))
}

/// Hay otro proceso con el mismo ejecutable que éste.
pub fn is_running_elsewhere() -> Result<bool, String> {
    let own_pid = std::process::id();
    let processes = processes().map_err(|e| e.to_string())?;
    let own_exe = processes.iter().find(|(pid, ..)| *pid == own_pid).map(|(_, _, name)| name.as_str());
    let own_exe = own_exe.ok_or("este proceso no sale en la lista")?;
    Ok(has_twin(&processes, own_pid, own_exe))
}

fn has_twin(processes: &[ProcessEntry], own_pid: u32, own_exe: &str) -> bool {
    processes.iter().any(|(pid, _, name)| *pid != own_pid && name.eq_ignore_ascii_case(own_exe))
}

/// (pid, pid del padre, nombre del ejecutable).
pub(super) type ProcessEntry = (u32, u32, String);

fn root_process(processes: &[ProcessEntry], exe: &str) -> Option<u32> {
    let matches = |name: &str| name.eq_ignore_ascii_case(exe);
    let same_app: Vec<u32> = processes.iter().filter(|(_, _, name)| matches(name)).map(|(pid, ..)| *pid).collect();
    processes
        .iter()
        .filter(|(pid, parent, name)| matches(name) && !same_app.contains(parent) && *pid != 0)
        .map(|(pid, ..)| *pid)
        .min()
}

pub(super) fn processes() -> windows::core::Result<Vec<ProcessEntry>> {
    // SAFETY: instantánea de procesos; el handle se cierra antes de salir.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)? };
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut list = Vec::new();
    // SAFETY: `entry` lleva su tamaño en `dwSize`, como piden las dos funciones.
    let mut next = unsafe { Process32FirstW(snapshot, &mut entry) };
    while next.is_ok() {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        list.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
        // SAFETY: ídem.
        next = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    // SAFETY: handle propio de `CreateToolhelp32Snapshot`.
    unsafe { CloseHandle(snapshot)? };
    Ok(list)
}

/// Avisa cuando Windows termina de activar la captura. `#[implement]` lo hace
/// ágil (`IAgileObject`), como pide Windows: lo llama desde uno de sus hilos.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activation(Mutex<Option<mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activation_Impl {
    fn ActivateCompleted(&self, _operation: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        if let Some(done) = self.0.lock().ok().and_then(|mut done| done.take()) {
            let _ = done.send(());
        }
        Ok(())
    }
}

/// Cliente de audio sin inicializar para la captura de `pid` en `mode`.
pub(super) fn activate(pid: u32, mode: ProcessAudio) -> Result<IAudioClient, String> {
    let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    let loopback_mode = match mode {
        ProcessAudio::Only => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        ProcessAudio::AllBut => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    };
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: loopback_mode,
            },
        },
    };
    // Un PROPVARIANT VT_BLOB que apunta a `params` (vive hasta el final de la
    // función). Sin su `Drop`: PropVariantClear liberaría `params`, que no es de COM.
    let mut activation = ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: se escribe la variante `vt`/`blob` de una unión recién puesta a cero.
    unsafe {
        let value = &mut *activation.Anonymous.Anonymous;
        value.vt = VT_BLOB;
        value.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&raw mut params).cast(),
        };
    }
    let (done_tx, done_rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activation(Mutex::new(Some(done_tx))).into();
    // SAFETY: ruta y IID constantes; `activation` y `params` siguen vivos
    // mientras Windows los lee (la llamada los copia antes de volver).
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *activation),
            &handler,
        )
    }
    .map_err(|e| fail("no se pudo pedir la captura por proceso", e))?;
    done_rx.recv_timeout(ACTIVATION_TIMEOUT).map_err(|_| "Windows no activó la captura por proceso".to_string())?;
    let mut result = HRESULT(0);
    let mut client: Option<IUnknown> = None;
    // SAFETY: la operación ya terminó (lo avisó el handler); salidas locales.
    unsafe { operation.GetActivateResult(&mut result, &mut client) }.map_err(|e| fail("sin resultado de activación", e))?;
    result.ok().map_err(|e| fail("captura por proceso rechazada", e))?;
    client
        .ok_or_else(|| "la activación no devolvió cliente".to_string())?
        .cast::<IAudioClient>()
        .map_err(|e| fail("cliente de audio no válido", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, parent: u32, name: &str) -> ProcessEntry {
        (pid, parent, name.to_string())
    }

    #[test]
    fn the_root_of_the_app_tree_is_chosen() {
        let list = [
            entry(4, 0, "System"),
            entry(900, 600, "explorer.exe"),
            entry(1200, 900, "Spotify.exe"),
            entry(1300, 1200, "Spotify.exe"),
            entry(1400, 1200, "spotify.exe"),
        ];
        assert_eq!(root_process(&list, "spotify.EXE"), Some(1200));
        assert_eq!(root_process(&list, "Discord.exe"), None);
    }

    #[test]
    fn a_child_whose_parent_died_counts_as_a_root() {
        let list = [entry(1300, 1200, "Spotify.exe"), entry(1400, 1300, "Spotify.exe")];
        assert_eq!(root_process(&list, "Spotify.exe"), Some(1300));
    }

    #[test]
    fn apps_are_located_once_and_keep_their_process() {
        let list = [
            entry(100, 1, "steam.exe"),
            entry(110, 100, "Juego.exe"),
            entry(200, 1, "Discord.exe"),
            entry(150, 1, "Discord.exe"),
        ];
        let locate = |apps: &[(&str, Option<u32>)]| locate_apps(&list, apps);
        assert_eq!(locate(&[("Juego.exe", None)]), [AppProcess::Open(110)]);
        // Con Steam en la lista, el juego ya suena en su captura.
        assert_eq!(locate(&[("Juego.exe", None), ("Steam.exe", None)]), [AppProcess::Inside, AppProcess::Open(100)]);
        // Otra copia del programa no cambia la que se capta; si se cierra, sí.
        assert_eq!(locate(&[("Discord.exe", Some(200))]), [AppProcess::Open(200)]);
        assert_eq!(locate(&[("Discord.exe", Some(999))]), [AppProcess::Open(150)]);
        assert_eq!(locate(&[("Otro.exe", Some(200))]), [AppProcess::Closed]);
    }

    #[test]
    fn a_reused_parent_pid_does_not_loop() {
        let list = [entry(10, 20, "a.exe"), entry(20, 10, "b.exe")];
        assert_eq!(locate_apps(&list, &[("a.exe", None)]), [AppProcess::Open(10)]);
    }

    #[test]
    fn web_audio_belongs_to_the_app_that_hosts_it() {
        let list = [entry(10, 1, "WhatsApp.exe"), entry(11, 10, "msedgewebview2.exe"), entry(12, 11, "msedgewebview2.exe")];
        assert_eq!(app_of(&list, 12), Some((10, "WhatsApp.exe")));
        assert_eq!(app_of(&list, 99), None);
    }

    #[test]
    fn another_instance_is_told_apart_from_this_one() {
        let list = [entry(10, 1, "app.exe"), entry(11, 1, "otra.exe")];
        assert!(!has_twin(&list, 10, "app.exe"), "uno mismo no cuenta");
        assert!(has_twin(&list, 12, "APP.exe"));
        assert!(is_running_elsewhere().is_ok());
    }

    #[test]
    fn lists_this_process() {
        let me = std::process::id();
        assert!(processes().unwrap().iter().any(|(pid, ..)| *pid == me));
    }
}
