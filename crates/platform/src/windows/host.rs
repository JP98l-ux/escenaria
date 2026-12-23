//! Implementación de `host` para Windows.

use super::{HostInfo, Thermal};
use crate::windows::{from_wide, wide};
use std::path::Path;
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Power::{
    GetSystemPowerStatus, POWER_REQUEST_TYPE, PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired,
    PowerRequestSystemRequired, PowerSetRequest, SYSTEM_POWER_STATUS,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::{
    GetLogicalProcessorInformation, GlobalMemoryStatusEx, MEMORYSTATUSEX, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
use windows::core::{HSTRING, PWSTR};

/// `SYSTEM_POWER_STATUS::SystemStatusFlag` con el ahorro de batería activo.
const BATTERY_SAVER_ON: u8 = 1;
/// `POWER_REQUEST_CONTEXT_VERSION` (está en SystemServices; no merece la feature).
const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
const CPU_KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
const OS_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

/// Windows no publica un estado térmico: siempre nominal. El «bajo consumo»
/// es el ahorro de batería.
pub fn power_state() -> (Thermal, bool) {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: `status` es una estructura local del tipo que espera la llamada.
    let ok = unsafe { GetSystemPowerStatus(&mut status) }.is_ok();
    (Thermal::Nominal, ok && status.SystemStatusFlag == BATTERY_SAVER_ON)
}

/// Uso de la GPU (0–100): el motor más ocupado de todos los adaptadores (el
/// compositor de Direct3D no expone un id de registro). `None` en la primera
/// llamada: el porcentaje sale de comparar dos muestras.
pub fn gpu_utilization() -> Option<f32> {
    crate::windows::pdh::gpu_utilization()
}

pub fn host_info() -> HostInfo {
    let logical = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
    let (total_memory, free_memory) = memory().unwrap_or((0, 0));
    let (gpu_model, gpu_vendor_id) = primary_gpu().unwrap_or_else(|| ("unknown".into(), 0));
    let build = reg_string(OS_KEY, "CurrentBuild").unwrap_or_default();
    HostInfo {
        cpu: reg_string(CPU_KEY, "ProcessorNameString").map_or_else(|| "unknown".into(), |s| s.trim().to_string()),
        physical_cores: physical_cores().unwrap_or(logical),
        logical_cores: logical,
        total_memory,
        free_memory,
        os_name: "Windows",
        os_version: format!("10.0.{build}"),
        os_release: reg_string(OS_KEY, "DisplayVersion").unwrap_or_else(|| "unknown".into()),
        gpu_model,
        gpu_vendor_id,
    }
}

/// Memoria física total y disponible, en bytes.
fn memory() -> Option<(u64, u64)> {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: estructura local con `dwLength` puesto, como exige la llamada.
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some((status.ullTotalPhys, status.ullAvailPhys))
}

fn physical_cores() -> Option<u64> {
    type Info = SYSTEM_LOGICAL_PROCESSOR_INFORMATION;
    let mut bytes = 0u32;
    // SAFETY: sin búfer sólo devuelve en `bytes` el tamaño necesario (con un error esperado).
    let _ = unsafe { GetLogicalProcessorInformation(None, &mut bytes) };
    let capacity = bytes as usize / size_of::<Info>();
    if capacity == 0 {
        return None;
    }
    let mut infos = vec![Info::default(); capacity];
    // SAFETY: `infos` tiene sitio para `bytes` bytes.
    unsafe { GetLogicalProcessorInformation(Some(infos.as_mut_ptr()), &mut bytes) }.ok()?;
    let filled = (bytes as usize / size_of::<Info>()).min(capacity);
    let cores = infos[..filled].iter().filter(|info| info.Relationship == RelationProcessorCore).count();
    (cores > 0).then_some(cores as u64)
}

/// Primer adaptador por hardware (el del escritorio): nombre y vendor ID PCI.
fn primary_gpu() -> Option<(String, u32)> {
    // SAFETY: crear la fábrica DXGI no tiene requisitos.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    (0..)
        // SAFETY: índice cualquiera; al acabarse devuelve error y se para.
        .map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok())
        // SAFETY: adaptador válido devuelto por la fábrica.
        .filter_map(|adapter| unsafe { adapter.GetDesc1() }.ok())
        .find(|desc| desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
        .map(|desc| (from_wide(&desc.Description), desc.VendorId))
}

/// Valor de texto de `HKEY_LOCAL_MACHINE\subkey`.
fn reg_string(subkey: &str, value: &str) -> Option<String> {
    let (subkey, value) = (HSTRING::from(subkey), HSTRING::from(value));
    let mut bytes = 0u32;
    // SAFETY: cadenas terminadas en NUL; sin búfer sólo consulta el tamaño.
    let status = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, &subkey, &value, RRF_RT_REG_SZ, None, None, Some(&mut bytes)) };
    if status != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut text = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: `text` tiene al menos `bytes` bytes y la llamada no escribe más.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &subkey,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    (status == ERROR_SUCCESS).then(|| from_wide(&text))
}

/// Idiomas de la interfaz del usuario (`es-MX`, `en-US`…), en orden. Si el
/// sistema no responde, las variables de entorno de idioma.
pub fn preferred_languages() -> Vec<String> {
    system_languages()
        .unwrap_or_else(|| ["LC_ALL", "LANG", "LANGUAGE"].iter().filter_map(|key| std::env::var(key).ok()).collect())
}

fn system_languages() -> Option<Vec<String>> {
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: sin búfer sólo devuelve el tamaño (en caracteres) en `len`.
    unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut len) }.ok()?;
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `buffer` tiene los `len` caracteres que pidió la llamada anterior.
    unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, Some(PWSTR(buffer.as_mut_ptr())), &mut len) }
        .ok()?;
    // Cadenas separadas por NUL y terminadas con un NUL doble.
    Some(buffer.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect())
}

/// Bytes libres para el usuario (respeta cuotas) en el volumen de `dir`.
pub fn free_disk_space(dir: &Path) -> Option<u64> {
    let dir = HSTRING::from(dir);
    let mut free = 0u64;
    // SAFETY: ruta terminada en NUL y salida local.
    unsafe { GetDiskFreeSpaceExW(&dir, Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// Petición de energía: impide el reposo por inactividad (y el apagado de la
/// pantalla si se pide) mientras viva. A diferencia de `SetThreadExecutionState`
/// no depende del hilo que la crea ni del que la suelta.
pub struct KeepAwake {
    request: Option<HANDLE>,
    keep_display: bool,
}

// SAFETY: el handle de una petición de energía es del proceso y vale en
// cualquier hilo; sólo se usa al crearla y en `Drop`.
unsafe impl Send for KeepAwake {}
// SAFETY: `KeepAwake` no expone el handle ni lo usa a través de `&self` fuera de su creación y `Drop`.
unsafe impl Sync for KeepAwake {}

type PowerCall = unsafe fn(HANDLE, POWER_REQUEST_TYPE) -> windows::core::Result<()>;

impl KeepAwake {
    pub fn begin(keep_display: bool, reason: &str) -> Self {
        let mut reason = wide(reason);
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
        };
        // SAFETY: `context` y su cadena (terminada en NUL) viven durante la
        // llamada, que copia el motivo.
        let request = match unsafe { PowerCreateRequest(&context) } {
            Ok(request) => Some(request),
            Err(e) => {
                log::warn!("No se pudo impedir el reposo: {e}");
                None
            }
        };
        let this = Self { request, keep_display };
        this.apply(PowerSetRequest, "activar");
        this
    }

    fn apply(&self, call: PowerCall, what: &str) {
        let Some(request) = self.request else { return };
        let display = self.keep_display.then_some(PowerRequestDisplayRequired);
        for kind in std::iter::once(PowerRequestSystemRequired).chain(display) {
            // SAFETY: handle creado por `PowerCreateRequest` y aún abierto.
            if let Err(e) = unsafe { call(request, kind) } {
                log::warn!("No se pudo {what} la petición de energía {kind:?}: {e}");
            }
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.apply(PowerClearRequest, "liberar");
        if let Some(request) = self.request.take() {
            // SAFETY: handle propio y abierto, que se cierra una sola vez.
            let _ = unsafe { CloseHandle(request) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_machine() {
        let host = host_info();
        assert!(host.total_memory > 0 && host.free_memory <= host.total_memory);
        assert!(host.physical_cores >= 1 && host.physical_cores <= host.logical_cores);
        assert_ne!(host.cpu, "unknown");
        assert!(host.os_version.len() > "10.0.".len(), "{}", host.os_version);
    }

    #[test]
    fn reads_languages_and_disk_space() {
        assert!(!preferred_languages().is_empty());
        assert!(free_disk_space(&std::env::temp_dir()).is_some_and(|free| free > 0));
        assert_eq!(free_disk_space(Path::new(r"Z:\no\existe\escenaria")), None);
    }

    #[test]
    fn keep_awake_is_released_on_drop() {
        let awake = KeepAwake::begin(true, "prueba de Escenaria");
        assert!(awake.request.is_some());
        drop(awake);
    }
}
