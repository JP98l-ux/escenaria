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
type ProcessEntry = (u32, u32, String);

fn root_process(processes: &[ProcessEntry], exe: &str) -> Option<u32> {
    let matches = |name: &str| name.eq_ignore_ascii_case(exe);
    let same_app: Vec<u32> = processes.iter().filter(|(_, _, name)| matches(name)).map(|(pid, ..)| *pid).collect();
    processes
        .iter()
        .filter(|(pid, parent, name)| matches(name) && !same_app.contains(parent) && *pid != 0)
        .map(|(pid, ..)| *pid)
        .min()
}

fn processes() -> windows::core::Result<Vec<ProcessEntry>> {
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
