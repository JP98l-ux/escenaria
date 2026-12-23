//! Prioridad de GPU para el trabajo de Escenaria (captura, composición, codificación).
//!
//! Con un juego que llena la GPU, el planificador de Windows atiende primero al
//! juego: los frames de Escenaria esperan en cola, llegan tarde y se pierden.
//! OBS hace lo mismo que aquí (libobs-d3d11 `set_priority`): sube la clase de
//! planificación del proceso y la prioridad de cada dispositivo, salvo en GPUs
//! de Intel. Se usa la clase alta y nunca «tiempo real», que pide administrador
//! y con algunos drivers cuelga el codificador.

use std::sync::Once;
use windows::Wdk::Graphics::Direct3D::{D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMTSetProcessSchedulingPriorityClass};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;

/// `ESCENARIA_GPU_PRIORITY=0` lo desactiva (comparar o descartar problemas de driver).
const DISABLE_ENV: &str = "ESCENARIA_GPU_PRIORITY";
/// Máximo que admite `IDXGIDevice::SetGPUThreadPriority` (de -7 a 7).
const DEVICE_PRIORITY: i32 = 7;
const INTEL_VENDOR_ID: u32 = 0x8086;

fn enabled() -> bool {
    std::env::var(DISABLE_ENV).map_or(true, |value| value != "0")
}

/// Sube la prioridad de `device` (y, la primera vez, la del proceso).
/// Si algo falla sólo se registra: la prioridad es una mejora, no un requisito.
pub(crate) fn raise(device: &ID3D11Device) {
    if !enabled() {
        return;
    }
    let Ok(dxgi) = device.cast::<IDXGIDevice>() else { return };
    // SAFETY: interfaces válidas del dispositivo recién creado; salida local.
    let vendor = unsafe { dxgi.GetAdapter().and_then(|adapter| adapter.GetDesc()) }.map(|desc| desc.VendorId);
    if vendor.is_ok_and(|id| id == INTEL_VENDOR_ID) {
        return;
    }
    raise_process_once();
    // SAFETY: valor dentro del rango documentado.
    if let Err(e) = unsafe { dxgi.SetGPUThreadPriority(DEVICE_PRIORITY) } {
        log::warn!("No se pudo subir la prioridad de GPU del dispositivo: {e}");
    }
}

fn raise_process_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: pseudo-handle del proceso actual; clase válida.
        let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH) };
        if status.is_ok() {
            log::info!("Prioridad de GPU del proceso: alta");
        } else {
            log::warn!("No se pudo subir la prioridad de GPU del proceso (NTSTATUS {:#x})", status.0);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::d3d11::{Device, Draw, Format, UNIFORM_WORDS};
    use std::time::{Duration, Instant};

    /// Sombreado caro por píxel: hace de «juego» que llena la GPU.
    const HEAVY: &str = r#"
        cbuffer U : register(b0) { float4 color; float4 pad[8]; };
        float4 vs_main(uint id : SV_VertexID) : SV_Position {
            float2 p = float2((id == 1 || id == 3 || id == 4) ? 1.0 : 0.0, (id == 2 || id == 4 || id == 5) ? 1.0 : 0.0);
            return float4(p * 2.0 - 1.0, 0.0, 1.0);
        }
        float4 ps_main(float4 pos : SV_Position) : SV_Target {
            float v = pos.x * 0.001 + color.x;
            [loop] for (int i = 0; i < 1400; i++) { v = sin(v * 1.7 + pos.y * 0.0003) + cos(v); }
            return float4(frac(v), 0.0, 0.0, 1.0);
        }
    "#;

    /// Carga de GPU de prueba para medir Escenaria con un «juego» al lado:
    /// `ESCENARIA_GPU_PRIORITY=0 cargo test ... gpu_stress -- --ignored --nocapture`
    /// (sin prioridad, como un juego). Segundos en `STRESS_SECS` (60 por defecto).
    /// Imprime los fps que logra la carga en ventanas de 5 s.
    #[test]
    #[ignore]
    fn gpu_stress() {
        let secs = std::env::var("STRESS_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
        let device = Device::new(HEAVY).expect("dispositivo");
        let target = device.texture(Format::Bgra8, 2560, 1440, true).expect("textura");
        let (start, mut window, mut frames) = (Instant::now(), Instant::now(), 0u32);
        let mut times = Vec::new();
        while start.elapsed() < Duration::from_secs(secs) {
            let t = Instant::now();
            let mut uniforms = [0u32; UNIFORM_WORDS];
            uniforms[0] = (frames as f32).to_bits();
            assert!(device.draw(&target, [0.0; 4], &[Draw { uniforms, textures: [None; 2] }]));
            device.finish_shared();
            times.push(t.elapsed());
            frames += 1;
            if window.elapsed() >= Duration::from_secs(5) {
                times.sort();
                let p99 = times[times.len() * 99 / 100];
                eprintln!("STRESS {:.0} fps, p99 {:.1} ms", frames as f64 / window.elapsed().as_secs_f64(), p99.as_secs_f64() * 1e3);
                (window, frames) = (Instant::now(), 0);
                times.clear();
            }
        }
    }
}
