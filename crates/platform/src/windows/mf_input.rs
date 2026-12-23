//! Entrada por GPU del codificador de Media Foundation.
//!
//! El compositor deja cada frame en una textura NV12 compartida. Si el MFT
//! acepta Direct3D 11, el codificador la copia en la GPU a una muestra suya
//! (del asignador de muestras del MFT) y no pasa por la CPU. Si no (MFT por
//! software, otro tamaño de salida, asignador agotado), la lee a la CPU y
//! sigue el camino de siempre.

use super::cv::{PixelBuffer, SharedSurface};
use super::d3d11::{Nv12Reader, OpenedFences, open_texture, wait_idle};
use std::collections::HashMap;
use std::time::Duration;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Interface;

/// Desactiva la entrada por GPU (diagnóstico y comparación).
const CPU_INPUT_ENV: &str = "ESCENARIA_ENCODE_CPU";
/// Muestras de GPU que el MFT puede retener a la vez.
const MIN_SAMPLES: u32 = 4;
const MAX_SAMPLES: u32 = 16;
/// Texturas compartidas abiertas que se recuerdan (las del compositor son pocas y fijas).
const MAX_OPENED: usize = 16;
/// Espera máxima a la copia en la GPU antes de soltar la textura del compositor
/// (incluye lo que le falte al compositor por dibujar en ella).
const COPY_LIMIT: Duration = Duration::from_millis(100);

/// `true` salvo que se haya pedido la entrada por la CPU.
pub(super) fn enabled() -> bool {
    std::env::var_os(CPU_INPUT_ENV).is_none()
}

/// Dispositivo Direct3D del codificador (en el adaptador predeterminado, el
/// del compositor) y lo necesario para dar o leer sus texturas.
pub(super) struct GpuInput {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    /// Sólo si el MFT recibe muestras de GPU.
    allocator: Option<IMFVideoSampleAllocatorEx>,
    opened: HashMap<u64, ID3D11Texture2D>,
    fences: OpenedFences,
    reader: Nv12Reader,
}

impl GpuInput {
    pub(super) fn new() -> Option<Self> {
        let (mut device, mut context) = (None, None);
        // SAFETY: salidas locales; adaptador predeterminado.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;
        }
        let (device, context) = (device?, context?);
        super::gpu_priority::raise(&device);
        let (mut token, mut manager) = (0, None);
        // SAFETY: dispositivo propio. El MFT lo usa desde sus hilos y este
        // hilo copia en él: de ahí la protección multihilo. El gestor recibe
        // el dispositivo con su token.
        unsafe {
            let _ = device.cast::<ID3D11Multithread>().ok()?.SetMultithreadProtected(true);
            MFCreateDXGIDeviceManager(&mut token, &mut manager).ok()?;
            let manager = manager?;
            manager.ResetDevice(&device, token).ok()?;
            Some(Self { device, context, manager, allocator: None, opened: HashMap::new(), fences: OpenedFences::default(), reader: Nv12Reader::default() })
        }
    }

    /// Da el dispositivo a `transform` (antes de fijar sus tipos). `false` si no lo acepta.
    pub(super) fn attach(&self, transform: &IMFTransform) -> bool {
        // SAFETY: el MFT guarda su propia referencia al gestor, que vive mientras lo use.
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, self.manager.as_raw() as usize) }.is_ok()
    }

    /// Prepara las muestras de GPU del tipo de entrada `input` (NV12 del tamaño codificado).
    pub(super) fn prepare_samples(&mut self, input: &IMFMediaType) -> bool {
        let bind = [(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, 0];
        // SAFETY: llamadas COM con objetos válidos y salidas locales.
        let allocator = unsafe {
            let mut raw = std::ptr::null_mut();
            if MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw).is_err() || raw.is_null() {
                return false;
            }
            let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
            if allocator.SetDirectXManager(&self.manager).is_err() {
                return false;
            }
            // Primero como destino y muestreable (lo habitual en codificadores);
            // si el driver no lo deja, con lo que el asignador elija.
            let ready = bind.into_iter().any(|flags| {
                let mut attributes = None;
                if MFCreateAttributes(&mut attributes, 1).is_err() {
                    return false;
                }
                let Some(attributes) = attributes else { return false };
                if flags != 0 && attributes.SetUINT32(&MF_SA_D3D11_BINDFLAGS, flags).is_err() {
                    return false;
                }
                allocator.InitializeSampleAllocatorEx(MIN_SAMPLES, MAX_SAMPLES, &attributes, input).is_ok()
            });
            if !ready {
                return false;
            }
            allocator
        };
        self.allocator = Some(allocator);
        true
    }

    /// ¿Recibe el MFT muestras de GPU?
    pub(super) fn feeds_transform(&self) -> bool {
        self.allocator.is_some()
    }

    /// Muestra de GPU con una copia de `frame`, hecha antes de volver (el
    /// compositor puede reutilizar la textura en cuanto se suelte su frame).
    /// La GPU espera antes a que el compositor termine de dibujarlo.
    /// `None` si no se puede: asignador agotado, textura de otro adaptador…
    pub(super) fn sample(&mut self, frame: &PixelBuffer) -> Option<IMFSample> {
        let allocator = self.allocator.clone()?;
        let source = self.open_ready(frame)?;
        // SAFETY: llamadas COM con objetos válidos; `GetResource` deja una
        // referencia propia en `raw`, que pasa a `from_raw`. Origen y destino
        // son NV12 del mismo tamaño (el tipo de entrada del MFT).
        unsafe {
            let sample = allocator.AllocateSample().ok()?;
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0).ok()?.cast().ok()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw).ok()?;
            if raw.is_null() {
                return None;
            }
            let target = ID3D11Texture2D::from_raw(raw);
            let index = buffer.GetSubresourceIndex().ok()?;
            self.context.CopySubresourceRegion(&target, index, 0, 0, 0, &source, 0, None);
            wait_idle(&self.device, &self.context, COPY_LIMIT).then_some(sample)
        }
    }

    /// `frame` leído a la CPU (para el camino sin GPU).
    pub(super) fn read(&mut self, frame: &PixelBuffer) -> Option<PixelBuffer> {
        let texture = self.open_ready(frame)?;
        self.reader.read(&self.device, &self.context, &texture)
    }

    /// La textura de `frame` en este dispositivo, con la espera a que el
    /// compositor la termine ya encolada en la GPU.
    fn open_ready(&mut self, frame: &PixelBuffer) -> Option<ID3D11Texture2D> {
        let texture = self.open(frame.gpu_surface()?)?;
        self.fences.wait(&self.device, &self.context, frame).then_some(texture)
    }

    fn open(&mut self, surface: &SharedSurface) -> Option<ID3D11Texture2D> {
        if let Some(texture) = self.opened.get(&surface.id()) {
            return Some(texture.clone());
        }
        let texture = open_texture(&self.device, surface)?;
        if self.opened.len() >= MAX_OPENED {
            self.opened.clear();
        }
        self.opened.insert(surface.id(), texture.clone());
        Some(texture)
    }
}

impl Drop for GpuInput {
    fn drop(&mut self) {
        if let Some(allocator) = &self.allocator {
            // SAFETY: suelta las muestras libres; las retenidas se liberan al volver.
            let _ = unsafe { allocator.UninitializeSampleAllocator() };
        }
    }
}
