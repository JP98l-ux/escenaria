//! Direct3D 11 para el compositor: dispositivo, texturas, un pase de dibujo
//! de quads con un shader HLSL y lectura de vuelta a la CPU.
//!
//! El shader y la lógica de capas los pone el compositor; aquí sólo está lo
//! que necesita `unsafe`. Todo se usa desde un único hilo (el del compositor):
//! los tipos no son `Send`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use super::cv::{GpuReady, PixelBuffer, SharedFence, SharedSurface};
use windows::Win32::Foundation::{CloseHandle, E_POINTER, GENERIC_ALL, HMODULE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_RASTERIZER_DESC, ID3D11RasterizerState,
    D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, ID3D11Device1, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0, D3D11_RTV_DIMENSION_TEXTURE2D,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_RTV, D3D11_TEX2D_SRV,
    D3D11_FENCE_FLAG_NONE, D3D11_FENCE_FLAG_SHARED, D3D11_MAP_FLAG_DO_NOT_WAIT, ID3D11Device5, ID3D11DeviceContext4,
    ID3D11Fence,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIResource1};
use windows::core::{BOOL, Interface, PCSTR, PCWSTR, s};

/// Palabras de 32 bits de los uniformes de cada quad (`cbuffer` de 144 bytes).
pub const UNIFORM_WORDS: usize = 36;
/// Quads por pase: un rectángulo, dos triángulos.
const VERTICES_PER_QUAD: u32 = 6;
/// Lado máximo de una textura en el nivel 11_0.
const MAX_SIDE: usize = 16384;
/// Espera máxima a que la GPU termine un frame que se pasa a otro dispositivo.
const SHARED_FINISH_LIMIT: std::time::Duration = std::time::Duration::from_millis(100);
/// Texturas intermedias por tamaño para subir y leer sin esperar a la GPU:
/// mientras ésta usa una, la CPU llena o lee otra.
const STAGING_RING: usize = 3;
/// Las de un tamaño que lleva tantos frames sin usarse se sueltan. Cada lienzo
/// cuenta los suyos: con los dos activos, la mitad de tiempo.
const STAGING_IDLE_FRAMES: u64 = 120;
/// Fences de otros dispositivos que se recuerdan abiertas (una por captura y la del compositor).
const MAX_OPENED_FENCES: usize = 16;

/// Formato de una textura.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Bgra8,
    R8,
    Rg8,
}

impl Format {
    fn dxgi(self) -> DXGI_FORMAT {
        match self {
            Format::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
            Format::R8 => DXGI_FORMAT_R8_UNORM,
            Format::Rg8 => DXGI_FORMAT_R8G8_UNORM,
        }
    }

    /// Bytes por píxel.
    pub fn bytes(self) -> usize {
        match self {
            Format::Bgra8 => 4,
            Format::R8 => 1,
            Format::Rg8 => 2,
        }
    }
}

/// Textura que se puede muestrear y, si se creó así, usar como destino.
#[derive(Clone)]
pub struct Texture {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    target: Option<ID3D11RenderTargetView>,
    pub width: usize,
    pub height: usize,
    pub format: Format,
}

impl Texture {
    /// Es la misma textura de la GPU, no una copia.
    pub fn is_same(&self, other: &Self) -> bool {
        self.texture == other.texture
    }
}

/// Un quad: sus uniformes y hasta tres texturas (t0, t1, t2).
pub struct Draw<'a> {
    pub uniforms: [u32; UNIFORM_WORDS],
    pub textures: [Option<&'a Texture>; 2],
}

/// Dispositivo, shaders y estado de dibujo. Se comparte (`Rc`) entre lienzos.
#[derive(Clone)]
pub struct Device(Rc<Inner>);

struct Inner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    uniforms: ID3D11Buffer,
    adapter: String,
    /// Texturas de lectura y de subida por formato y tamaño (se reutilizan cada frame).
    staging: RefCell<HashMap<(Format, usize, usize, Access), StagingRing>>,
    /// Frames terminados (`end_frame`), para saber qué tamaños ya no se usan.
    frame: Cell<u64>,
    /// Marca qué parte de lo encolado ya terminó la GPU. `None`: el driver no tiene fences.
    fence: RefCell<Option<GpuFence>>,
    opened: RefCell<OpenedFences>,
}

/// Lecturas sin esperar de un mismo origen (`Device::read_recent`): las de
/// cada lienzo van aparte para no mezclar sus imágenes.
#[derive(Default)]
pub struct Readback {
    key: Option<(Format, usize, usize)>,
    ring: StagingRing,
}

impl Readback {
    /// Ancho y alto de las copias que aún no se han leído, si queda alguna.
    pub fn pending_size(&self) -> Option<(usize, usize)> {
        self.key.filter(|_| !self.ring.pending.is_empty()).map(|(_, width, height)| (width, height))
    }
}

/// Texturas intermedias de un formato y tamaño, usadas por turnos.
#[derive(Default)]
struct StagingRing {
    textures: Vec<ID3D11Texture2D>,
    /// Lecturas encoladas sin leer aún, de la más antigua a la más reciente.
    pending: std::collections::VecDeque<usize>,
    /// La siguiente a usar si todas están ocupadas (la más antigua).
    next: usize,
    /// Último frame (`Inner::frame`) en que se usó.
    used: u64,
}

/// Para qué es una textura intermedia de la CPU.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Access {
    Read,
    Write,
}

/// ¿Se puede leer `texture` entera a `out` con filas de `stride` bytes?
fn readable(texture: &Texture, out: &[u8], stride: usize) -> bool {
    let row = texture.width * texture.format.bytes();
    if stride < row || out.len() < stride * (texture.height - 1) + row {
        return false;
    }
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: textura válida; sólo consulta.
    unsafe { texture.texture.GetDesc(&mut desc) };
    // Un plano de una textura NV12 no se copia entero a una de un plano.
    desc.Format == texture.format.dxgi()
}

/// La GPU se perdió para `device` (el driver se reinició o se actualizó, cambió
/// el adaptador…): nada de lo que se cree con él volverá a funcionar.
pub(crate) fn is_lost(device: &ID3D11Device) -> bool {
    // SAFETY: dispositivo válido; sólo consulta.
    unsafe { device.GetDeviceRemovedReason() }.is_err()
}

/// Dispositivo D3D11 por hardware con soporte BGRA (para Direct2D y WGC).
pub(crate) fn create_device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: salidas locales; sin adaptador (el predeterminado) ni módulo de software.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let missing = || windows::core::Error::from(E_POINTER);
    let (device, context) = (device.ok_or_else(missing)?, context.ok_or_else(missing)?);
    super::gpu_priority::raise(&device);
    Ok((device, context))
}

/// Textura BGRA de `width`×`height` en `device` que otro dispositivo del mismo
/// adaptador puede abrir (`Device::open_shared`) con el handle NT que la acompaña.
pub(crate) fn shared_texture(device: &ID3D11Device, width: u32, height: u32) -> Option<(ID3D11Texture2D, SharedSurface)> {
    create_shared(device, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE.0 as u32, width, height)
}

fn create_shared(
    device: &ID3D11Device,
    format: DXGI_FORMAT,
    bind: u32,
    width: u32,
    height: u32,
) -> Option<(ID3D11Texture2D, SharedSurface)> {
    if !(1..=MAX_SIDE as u32).contains(&width) || !(1..=MAX_SIDE as u32).contains(&height) {
        return None;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
    };
    let mut texture = None;
    // SAFETY: descripción válida (tamaño comprobado) y salida local; el handle
    // NT que devuelve `CreateSharedHandle` pasa a ser de `SharedSurface`.
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture)).ok()?;
        let texture = texture?;
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        let handle = texture.cast::<IDXGIResource1>().ok()?.CreateSharedHandle(None, access, PCWSTR::null()).ok()?;
        Some((texture, SharedSurface::new(handle)))
    }
}

/// Abre en `device` la textura compartida de otro dispositivo del mismo adaptador.
pub(crate) fn open_texture(device: &ID3D11Device, surface: &SharedSurface) -> Option<ID3D11Texture2D> {
    // SAFETY: handle NT vivo (lo guarda `surface`).
    unsafe { device.cast::<ID3D11Device1>().ok()?.OpenSharedResource1(surface.handle()).ok() }
}

/// Vistas de un plano de una textura NV12: el formato elige el plano (`R8`,
/// luma, a tamaño completo; `Rg8`, croma, a la mitad).
fn nv12_plane(device: &ID3D11Device, texture: &ID3D11Texture2D, format: Format, size: (usize, usize), render_target: bool) -> Option<Texture> {
    let srv = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format.dxgi(),
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 } },
    };
    let rtv = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format.dxgi(),
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
    };
    let (mut view, mut target) = (None, None);
    // SAFETY: descripciones locales válidas para una textura NV12 de este dispositivo; salidas locales.
    unsafe {
        device.CreateShaderResourceView(texture, Some(&srv), Some(&mut view)).ok()?;
        if render_target {
            device.CreateRenderTargetView(texture, Some(&rtv), Some(&mut target)).ok()?;
        }
    }
    Some(Texture { texture: texture.clone(), view: view?, target, width: size.0, height: size.1, format })
}

fn nv12_planes(device: &ID3D11Device, texture: &ID3D11Texture2D, width: usize, height: usize, render_target: bool) -> Option<[Texture; 2]> {
    Some([
        nv12_plane(device, texture, Format::R8, (width, height), render_target)?,
        nv12_plane(device, texture, Format::Rg8, (width / 2, height / 2), render_target)?,
    ])
}

/// Destino NV12 compartido: el compositor dibuja en sus dos planos y el
/// codificador lo abre en su dispositivo sin pasar por la CPU.
pub struct SharedNv12 {
    planes: [Texture; 2],
    surface: Arc<SharedSurface>,
}

impl SharedNv12 {
    /// Luma y croma, como destinos de dibujo y para muestrear.
    pub fn planes(&self) -> &[Texture; 2] {
        &self.planes
    }

    /// Id de la superficie (el mismo que da `PixelBuffer::gpu_surface`).
    pub fn id(&self) -> u64 {
        self.surface.id()
    }

    /// Ningún frame suyo sigue vivo fuera: se puede volver a dibujar en él.
    pub fn is_free(&self) -> bool {
        Arc::strong_count(&self.surface) == 1
    }

    /// Frame NV12 (rango vídeo, BT.709) que apunta a esta textura.
    pub fn frame(&self) -> Option<PixelBuffer> {
        PixelBuffer::from_gpu_nv12(self.surface.clone(), self.planes[0].width, self.planes[0].height)
    }
}

/// Lee texturas NV12 a la CPU con una textura intermedia que se reutiliza
/// mientras no cambie el tamaño. Para quien no puede usar la textura en la GPU
/// (codificador por software, otro tamaño de salida).
#[derive(Default)]
pub(crate) struct Nv12Reader {
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Nv12Reader {
    /// Copia `texture` (NV12 de `device`) a un buffer NV12 de la CPU.
    pub(crate) fn read(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, texture: &ID3D11Texture2D) -> Option<PixelBuffer> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: textura válida; sólo consulta.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_NV12 {
            return None;
        }
        let staging = self.staging(device, &desc)?;
        let pool = super::cv::BufferPool::new(desc.Width, desc.Height, super::cv::format::NV12_VIDEO_RANGE, super::cv::ColorMatrix::Bt709)?;
        let mut buffer = pool.next_mut()?;
        let (w, h) = (desc.Width as usize, desc.Height as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: misma forma y formato. Mapeada, la textura NV12 son `h` filas
        // de luma y detrás `h / 2` de croma, todas de `RowPitch` bytes; cada
        // fila copiada (`w` bytes) cae dentro.
        unsafe {
            context.CopyResource(&staging, texture);
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData as *const u8;
            let mut lock = buffer.lock();
            for (index, rows, offset) in [(0, h, 0), (1, h / 2, pitch * h)] {
                let Some(plane) = lock.as_mut().and_then(|l| l.plane_mut(index)) else { break };
                for y in 0..rows {
                    let src = std::slice::from_raw_parts(base.add(offset + y * pitch), w);
                    plane.data[y * plane.stride..y * plane.stride + w].copy_from_slice(src);
                }
            }
            drop(lock);
            context.Unmap(&staging, 0);
        }
        Some(buffer.into_shared())
    }

    fn staging(&mut self, device: &ID3D11Device, source: &D3D11_TEXTURE2D_DESC) -> Option<ID3D11Texture2D> {
        if let Some((texture, w, h)) = &self.staging
            && (*w, *h) == (source.Width, source.Height)
        {
            return Some(texture.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: source.Width,
            Height: source.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: descripción válida; salida local.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }.ok()?;
        let staging = staging?;
        self.staging = Some((staging.clone(), source.Width, source.Height));
        Some(staging)
    }
}

/// Espera a que la GPU termine lo que `context` lleva encolado (con un límite):
/// otro dispositivo no ve el orden de éste, así que antes de pasarle una
/// textura recién escrita hay que esperar. `false` si no terminó a tiempo.
pub(crate) fn wait_idle(device: &ID3D11Device, context: &ID3D11DeviceContext, limit: std::time::Duration) -> bool {
    wait_fence(device, context, limit).unwrap_or_else(|| wait_polling(device, context, limit))
}

/// Espera dormida (sin gastar CPU) con una fence de D3D11.4 que avisa por un
/// evento. Con un juego ocupando la GPU la espera dura milisegundos: sondear
/// en bucle quemaba un núcleo por hilo y le robaba CPU al juego. `None`: el
/// driver no tiene fences.
fn wait_fence(device: &ID3D11Device, context: &ID3D11DeviceContext, limit: std::time::Duration) -> Option<bool> {
    const SIGNALED: u64 = 1;
    let device5 = device.cast::<ID3D11Device5>().ok()?;
    let context4 = context.cast::<ID3D11DeviceContext4>().ok()?;
    let millis = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: fence y evento propios de esta llamada; el evento se cierra
    // siempre antes de salir y nadie más lo usa.
    unsafe {
        let mut fence: Option<ID3D11Fence> = None;
        device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence).ok()?;
        let fence = fence?;
        let event = CreateEventW(None, false, false, PCWSTR::null()).ok()?;
        let armed = context4.Signal(&fence, SIGNALED).is_ok() && fence.SetEventOnCompletion(SIGNALED, event).is_ok();
        let done = armed.then(|| {
            context.Flush();
            WaitForSingleObject(event, millis) == WAIT_OBJECT_0
        });
        let _ = CloseHandle(event);
        done
    }
}

/// Lo de antes de las fences: consulta de evento sondeada cediendo el hilo.
fn wait_polling(device: &ID3D11Device, context: &ID3D11DeviceContext, limit: std::time::Duration) -> bool {
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    let mut query = None;
    // SAFETY: descripción local; la consulta se usa sólo en este contexto.
    unsafe {
        if device.CreateQuery(&desc, Some(&mut query)).is_err() {
            return false;
        }
        let Some(query) = query else { return false };
        context.End(&query);
        context.Flush();
        let start = std::time::Instant::now();
        loop {
            let mut done = BOOL(0);
            let ready = context
                .GetData(&query, Some((&mut done as *mut BOOL).cast()), std::mem::size_of::<BOOL>() as u32, 0)
                .is_ok();
            if ready && done.as_bool() {
                return true;
            }
            if start.elapsed() > limit {
                return false;
            }
            std::thread::yield_now();
        }
    }
}

/// Fence compartida de un dispositivo que escribe texturas para otros. Tras
/// encolar un frame se señala (`signal`) y el frame viaja con ese punto: quien
/// lo lee espera en su cola de la GPU (`OpenedFences::wait`), y quien lo
/// escribió no tiene que esperar en la CPU a que la GPU acabe (con un juego
/// ocupándola, esa espera eran decenas de milisegundos por frame).
pub(crate) struct GpuFence {
    fence: ID3D11Fence,
    context: ID3D11DeviceContext4,
    shared: Arc<SharedFence>,
    value: u64,
}

impl GpuFence {
    /// `None` si el driver no tiene fences compartidas (D3D11.4).
    pub(crate) fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Option<Self> {
        let device5 = device.cast::<ID3D11Device5>().ok()?;
        let context = context.cast::<ID3D11DeviceContext4>().ok()?;
        // SAFETY: salida local; el handle NT pasa a ser de `SharedFence`, que lo cierra.
        unsafe {
            let mut fence: Option<ID3D11Fence> = None;
            device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence).ok()?;
            let fence = fence?;
            let handle = fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()).ok()?;
            Some(Self { fence, context, shared: Arc::new(SharedFence::new(handle)), value: 0 })
        }
    }

    /// Marca el final de lo encolado hasta ahora y lo manda a la GPU (sin el
    /// `Flush`, otro dispositivo podría quedarse esperando una señal que este
    /// contexto aún no envió).
    pub(crate) fn signal(&mut self) -> Option<GpuReady> {
        let value = self.value + 1;
        // SAFETY: fence y contexto de este dispositivo.
        unsafe {
            self.context.Signal(&self.fence, value).ok()?;
            self.context.Flush();
        }
        self.value = value;
        Some(GpuReady::new(self.shared.clone(), value))
    }

    /// Hasta qué señal ha terminado ya la GPU.
    pub(crate) fn completed(&self) -> u64 {
        // SAFETY: fence válida; sólo consulta.
        unsafe { self.fence.GetCompletedValue() }
    }

    fn id(&self) -> u64 {
        self.shared.id()
    }
}

/// Fences de otros dispositivos ya abiertas en uno, por id.
#[derive(Default)]
pub(crate) struct OpenedFences(HashMap<u64, ID3D11Fence>);

impl OpenedFences {
    /// Pone en la cola de la GPU de `context` la espera a que `frame` esté
    /// terminado; la CPU sigue sin esperar. `false` si no se pudo (el frame no
    /// se debe leer: podría estar a medio escribir).
    pub(crate) fn wait(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, frame: &PixelBuffer) -> bool {
        let Some(ready) = frame.gpu_ready() else { return true };
        let Some(fence) = self.open(device, ready.fence()) else { return false };
        let Ok(context4) = context.cast::<ID3D11DeviceContext4>() else { return false };
        // SAFETY: fence abierta en este dispositivo; la espera la hace la GPU.
        unsafe { context4.Wait(&fence, ready.value()) }.is_ok()
    }

    fn open(&mut self, device: &ID3D11Device, shared: &SharedFence) -> Option<ID3D11Fence> {
        if let Some(fence) = self.0.get(&shared.id()) {
            return Some(fence.clone());
        }
        let device5 = device.cast::<ID3D11Device5>().ok()?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: handle NT vivo (lo guarda `shared`); salida local.
        unsafe { device5.OpenSharedFence(shared.handle(), &mut fence) }.ok()?;
        let fence = fence?;
        if self.0.len() >= MAX_OPENED_FENCES {
            self.0.clear();
        }
        self.0.insert(shared.id(), fence.clone());
        Some(fence)
    }
}

fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: el código fuente vive durante la llamada; salidas locales.
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("compositor.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        let detail = errors.map(|blob| String::from_utf8_lossy(blob_bytes(&blob)).into_owned()).unwrap_or_default();
        return Err(format!("{e}: {detail}"));
    }
    code.ok_or_else(|| "el compilador no devolvió código".into())
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: el blob es dueño de `GetBufferSize` bytes en `GetBufferPointer` mientras viva.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }
}

impl Device {
    /// Crea el dispositivo y compila `hlsl`, que debe tener los puntos de
    /// entrada `vs_main` (vértices, sin búfer: `SV_VertexID`) y `ps_main`, y
    /// un `cbuffer` en `b0` de `UNIFORM_WORDS` palabras.
    pub fn new(hlsl: &str) -> Result<Self, String> {
        let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
        let (device, context) = create_device().map_err(|e| fail("sin dispositivo Direct3D 11", e))?;
        let vs = compile(hlsl, s!("vs_main"), s!("vs_5_0"))?;
        let ps = compile(hlsl, s!("ps_main"), s!("ps_5_0"))?;
        let (mut vertex, mut pixel, mut sampler, mut blend, mut uniforms) = (None, None, None, None, None);
        let mut rasterizer = None;
        // Sin descartar caras: los quads pueden llegar en cualquier sentido.
        let rasterizer_desc =
            D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        // Mezcla «source-over» con color premultiplicado.
        let target_blend = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let blend_desc = D3D11_BLEND_DESC { RenderTarget: [target_blend; 8], ..Default::default() };
        let buffer_desc = D3D11_BUFFER_DESC {
            ByteWidth: (UNIFORM_WORDS * 4) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        // SAFETY: bytecode recién compilado, descripciones locales válidas y salidas locales.
        unsafe {
            device.CreateVertexShader(blob_bytes(&vs), None, Some(&mut vertex)).map_err(|e| fail("vertex shader", e))?;
            device.CreatePixelShader(blob_bytes(&ps), None, Some(&mut pixel)).map_err(|e| fail("pixel shader", e))?;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).map_err(|e| fail("sampler", e))?;
            device.CreateBlendState(&blend_desc, Some(&mut blend)).map_err(|e| fail("mezcla", e))?;
            device.CreateBuffer(&buffer_desc, None, Some(&mut uniforms)).map_err(|e| fail("uniformes", e))?;
            device.CreateRasterizerState(&rasterizer_desc, Some(&mut rasterizer)).map_err(|e| fail("rasterizado", e))?;
        }
        let missing = || "Direct3D no devolvió un objeto".to_string();
        let fence = GpuFence::new(&device, &context);
        if fence.is_none() {
            log::info!("La GPU no tiene fences compartidas: el compositor espera a cada frame en la CPU");
        }
        Ok(Self(Rc::new(Inner {
            adapter: adapter_name(&device).unwrap_or_default(),
            fence: RefCell::new(fence),
            opened: RefCell::default(),
            device,
            context,
            vertex: vertex.ok_or_else(missing)?,
            pixel: pixel.ok_or_else(missing)?,
            sampler: sampler.ok_or_else(missing)?,
            blend: blend.ok_or_else(missing)?,
            rasterizer: rasterizer.ok_or_else(missing)?,
            uniforms: uniforms.ok_or_else(missing)?,
            staging: RefCell::default(),
            frame: Cell::default(),
        })))
    }

    /// La GPU se perdió: hay que crear otro `Device` y todo lo que dependía de éste.
    pub fn is_lost(&self) -> bool {
        is_lost(&self.0.device)
    }

    /// Nombre del adaptador (la GPU).
    pub fn adapter_name(&self) -> &str {
        &self.0.adapter
    }

    /// Textura nueva (sin contenido definido). `render_target`: se podrá dibujar en ella.
    pub fn texture(&self, format: Format, width: usize, height: usize, render_target: bool) -> Option<Texture> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return None;
        }
        let mut bind = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        if render_target {
            bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: format.dxgi(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let device = &self.0.device;
        let (mut texture, mut view, mut target) = (None, None, None);
        // SAFETY: descripción válida (tamaño comprobado) y salidas locales.
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut texture)).ok()?;
            let texture = texture.as_ref()?;
            device.CreateShaderResourceView(texture, None, Some(&mut view)).ok()?;
            if render_target {
                device.CreateRenderTargetView(texture, None, Some(&mut target)).ok()?;
            }
        }
        Some(Texture { texture: texture?, view: view?, target, width, height, format })
    }

    /// Abre en este dispositivo la textura compartida de otro (BGRA, sólo para
    /// muestrear). `None` si no se puede (p. ej. está en otro adaptador).
    pub fn open_shared(&self, surface: &SharedSurface) -> Option<Texture> {
        let device = &self.0.device;
        let texture = open_texture(device, surface)?;
        let (mut view, mut desc) = (None, D3D11_TEXTURE2D_DESC::default());
        // SAFETY: textura válida de este dispositivo; salidas locales.
        let texture = unsafe {
            texture.GetDesc(&mut desc);
            device.CreateShaderResourceView(&texture, None, Some(&mut view)).ok()?;
            texture
        };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return None;
        }
        let (width, height) = (desc.Width as usize, desc.Height as usize);
        Some(Texture { texture, view: view?, target: None, width, height, format: Format::Bgra8 })
    }

    /// Destino NV12 de `width`×`height` (lados pares) que otro dispositivo puede
    /// abrir. `None` si la GPU no deja dibujar en NV12 o compartirlo.
    pub fn shared_nv12(&self, width: usize, height: usize) -> Option<SharedNv12> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return None;
        }
        let device = &self.0.device;
        let bind = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
        let (texture, surface) = create_shared(device, DXGI_FORMAT_NV12, bind, width as u32, height as u32)?;
        let planes = nv12_planes(device, &texture, width, height, true)?;
        Some(SharedNv12 { planes, surface: Arc::new(surface) })
    }

    /// Abre en este dispositivo una textura NV12 compartida, plano a plano (sólo para muestrear).
    pub fn open_shared_nv12(&self, surface: &SharedSurface) -> Option<[Texture; 2]> {
        let device = &self.0.device;
        let texture = open_texture(device, surface)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: textura válida; sólo consulta.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_NV12 {
            return None;
        }
        nv12_planes(device, &texture, desc.Width as usize, desc.Height as usize, false)
    }

    /// Espera a que la GPU termine lo dibujado, antes de pasar una textura
    /// compartida a otro dispositivo. `false` si no terminó a tiempo.
    pub fn finish_shared(&self) -> bool {
        wait_idle(&self.0.device, &self.0.context, SHARED_FINISH_LIMIT)
    }

    /// Marca el final de lo encolado hasta ahora, sin esperar a la GPU: con
    /// ese punto, otro dispositivo espera en su propia cola (`PixelBuffer::with_gpu_ready`)
    /// y éste sabe cuándo terminó (`completed`). `None` sin fences.
    pub fn signal(&self) -> Option<GpuReady> {
        self.0.fence.borrow_mut().as_mut()?.signal()
    }

    /// La última señal (`signal`) que la GPU ya terminó. `None` sin fences.
    pub fn completed(&self) -> Option<u64> {
        self.0.fence.borrow().as_ref().map(GpuFence::completed)
    }

    /// Hace que la GPU espere a que otro dispositivo termine `frame` antes de
    /// lo que se encole después. `false`: no se puede leer todavía sin riesgo.
    pub fn wait_ready(&self, frame: &PixelBuffer) -> bool {
        let Some(ready) = frame.gpu_ready() else { return true };
        // Los frames propios ya van en orden en este contexto.
        if self.0.fence.borrow().as_ref().is_some_and(|own| own.id() == ready.fence().id()) {
            return true;
        }
        self.0.opened.borrow_mut().wait(&self.0.device, &self.0.context, frame)
    }

    /// Copia `data` (filas de `stride` bytes) a toda la textura.
    ///
    /// Pasa por una textura de subida propia en vez de `UpdateSubresource`: con
    /// ésta el driver guarda una copia de cada frame hasta que la GPU la gasta y
    /// no devuelve esa memoria (medido: ~1 GB más con dos fuentes de 1080p).
    pub fn upload(&self, texture: &Texture, data: &[u8], stride: usize) -> bool {
        let row = texture.width * texture.format.bytes();
        if stride < row || data.len() < stride * (texture.height - 1) + row {
            return false;
        }
        let Some((staging, mapped)) = self.map_for_upload(texture) else { return false };
        let context = &self.0.context;
        // SAFETY: misma forma y formato; la textura de subida llega mapeada y
        // se desmapea aquí, y cada fila cae dentro de `RowPitch × height` y de
        // `data` (comprobado arriba).
        unsafe {
            for y in 0..texture.height {
                let dst = std::slice::from_raw_parts_mut((mapped.pData as *mut u8).add(y * mapped.RowPitch as usize), row);
                dst.copy_from_slice(&data[y * stride..y * stride + row]);
            }
            context.Unmap(&staging, 0);
            context.CopyResource(&texture.texture, &staging);
        }
        true
    }

    /// Borra `target` con `clear` y dibuja cada quad encima, en orden.
    pub fn draw(&self, target: &Texture, clear: [f32; 4], draws: &[Draw<'_>]) -> bool {
        let Some(view) = &target.target else { return false };
        let inner = &self.0;
        let context = &inner.context;
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: target.width as f32,
            Height: target.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: todos los objetos son de este dispositivo y siguen vivos
        // durante el pase; los uniformes ocupan exactamente el búfer.
        unsafe {
            context.ClearRenderTargetView(view, &clear);
            context.OMSetRenderTargets(Some(&[Some(view.clone())]), None);
            context.OMSetBlendState(&inner.blend, None, u32::MAX);
            context.RSSetViewports(Some(&[viewport]));
            context.RSSetState(&inner.rasterizer);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&inner.vertex, None);
            context.PSSetShader(&inner.pixel, None);
            context.VSSetConstantBuffers(0, Some(&[Some(inner.uniforms.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(inner.uniforms.clone())]));
            context.PSSetSamplers(0, Some(&[Some(inner.sampler.clone())]));
            for draw in draws {
                context.UpdateSubresource(&inner.uniforms, 0, None, draw.uniforms.as_ptr().cast(), 0, 0);
                let views = draw.textures.map(|t| t.map(|t| t.view.clone()));
                context.PSSetShaderResources(0, Some(&views));
                context.Draw(VERTICES_PER_QUAD, 0);
            }
            // Sin recursos enlazados: el destino de este pase puede ser el origen del siguiente.
            context.PSSetShaderResources(0, Some(&[None, None, None]));
            context.OMSetRenderTargets(None, None);
        }
        true
    }

    /// Copia la textura a la CPU: `height` filas de `stride` bytes en `out`.
    /// Espera a que la GPU termine todo lo encolado antes.
    pub fn read(&self, texture: &Texture, out: &mut [u8], stride: usize) -> bool {
        if !readable(texture, out, stride) {
            return false;
        }
        let key = (texture.format, texture.width, texture.height, Access::Read);
        let mut rings = self.0.staging.borrow_mut();
        let ring = rings.entry(key).or_default();
        ring.used = self.0.frame.get();
        if ring.textures.is_empty() {
            let Some(staging) = self.create_staging(texture, Access::Read) else { return false };
            ring.textures.push(staging);
        }
        let staging = &ring.textures[0];
        // SAFETY: misma forma y formato que `texture`.
        unsafe { self.0.context.CopyResource(staging, &texture.texture) };
        self.copy_out(staging, (texture.format, texture.width, texture.height), out, stride, 0)
    }

    /// Como `read`, pero sin esperar a la GPU: encola la copia de `texture` en
    /// `ring` y deja en `out` la copia más reciente que la GPU ya terminó, de
    /// esta llamada o de una anterior con el mismo `ring` (para el preview, un
    /// frame de retraso no se nota). `false` si aún no hay ninguna.
    pub fn read_recent(&self, ring: &mut Readback, texture: &Texture, out: &mut [u8], stride: usize) -> bool {
        if !readable(texture, out, stride) {
            return false;
        }
        let key = (texture.format, texture.width, texture.height);
        if ring.key != Some(key) {
            *ring = Readback { key: Some(key), ..Readback::default() };
        }
        let ring = &mut ring.ring;
        // Con todas las copias aún en la GPU, esta vez no se copia.
        if ring.pending.len() < STAGING_RING {
            let ix = match (0..ring.textures.len()).find(|ix| !ring.pending.contains(ix)) {
                Some(ix) => ix,
                None => {
                    let Some(staging) = self.create_staging(texture, Access::Read) else { return false };
                    ring.textures.push(staging);
                    ring.textures.len() - 1
                }
            };
            // SAFETY: misma forma y formato que `texture`.
            unsafe {
                self.0.context.CopyResource(&ring.textures[ix], &texture.texture);
                self.0.context.Flush();
            }
            ring.pending.push_back(ix);
        }
        self.take_finished(ring, key, out, stride)
    }

    /// Deja en `out` la copia más reciente de `read_recent` que la GPU ya
    /// terminó, sin encolar otra. `false` si no hay ninguna nueva.
    pub fn read_pending(&self, ring: &mut Readback, out: &mut [u8], stride: usize) -> bool {
        let Some(key @ (format, width, height)) = ring.key else { return false };
        let row = width * format.bytes();
        if stride < row || out.len() < stride * (height - 1) + row {
            return false;
        }
        self.take_finished(&mut ring.ring, key, out, stride)
    }

    fn take_finished(&self, ring: &mut StagingRing, shape: (Format, usize, usize), out: &mut [u8], stride: usize) -> bool {
        // La GPU termina en orden: si la más reciente está lista, las anteriores sobran.
        for pos in (0..ring.pending.len()).rev() {
            let ix = ring.pending[pos];
            if self.copy_out(&ring.textures[ix], shape, out, stride, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32) {
                ring.pending.drain(..=pos);
                return true;
            }
        }
        false
    }

    /// Lee una textura de lectura ya copiada. Con `D3D11_MAP_FLAG_DO_NOT_WAIT`,
    /// `false` si la GPU aún no terminó la copia. `shape`: su formato, ancho y alto.
    fn copy_out(&self, staging: &ID3D11Texture2D, shape: (Format, usize, usize), out: &mut [u8], stride: usize, flags: u32) -> bool {
        let (format, width, height) = shape;
        let row = width * format.bytes();
        let context = &self.0.context;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: textura de lectura de la forma `shape` (quien llama comprobó
        // `out`); se desmapea aquí y cada fila leída cae dentro de `RowPitch × height`.
        unsafe {
            if context.Map(staging, 0, D3D11_MAP_READ, flags, Some(&mut mapped)).is_err() {
                return false;
            }
            for y in 0..height {
                let src = std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row);
                out[y * stride..y * stride + row].copy_from_slice(src);
            }
            context.Unmap(staging, 0);
        }
        true
    }

    /// Una textura de subida mapeada: la primera que la GPU ya terminó de
    /// copiar, sin esperar; si todas siguen en uso, una nueva o, con el máximo,
    /// la siguiente por turno (ahí sí se espera).
    fn map_for_upload(&self, texture: &Texture) -> Option<(ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE)> {
        let key = (texture.format, texture.width, texture.height, Access::Write);
        let mut rings = self.0.staging.borrow_mut();
        let ring = rings.entry(key).or_default();
        ring.used = self.0.frame.get();
        let context = &self.0.context;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let count = ring.textures.len();
        for step in 0..count {
            let ix = (ring.next + step) % count;
            // SAFETY: textura de subida de este dispositivo; quien recibe el mapeo la desmapea.
            if unsafe { context.Map(&ring.textures[ix], 0, D3D11_MAP_WRITE, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped)) }.is_ok() {
                ring.next = (ix + 1) % count;
                return Some((ring.textures[ix].clone(), mapped));
            }
        }
        let ix = if count < STAGING_RING {
            ring.textures.push(self.create_staging(texture, Access::Write)?);
            count
        } else {
            ring.next
        };
        // SAFETY: como arriba; esta vez esperando a que la GPU la suelte.
        unsafe { context.Map(&ring.textures[ix], 0, D3D11_MAP_WRITE, 0, Some(&mut mapped)) }.ok()?;
        ring.next = (ix + 1) % ring.textures.len();
        Some((ring.textures[ix].clone(), mapped))
    }

    fn create_staging(&self, texture: &Texture, access: Access) -> Option<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: texture.width as u32,
            Height: texture.height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture.format.dxgi(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: match access {
                Access::Read => D3D11_CPU_ACCESS_READ.0 as u32,
                Access::Write => D3D11_CPU_ACCESS_WRITE.0 as u32,
            },
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: descripción válida; salida local.
        unsafe { self.0.device.CreateTexture2D(&desc, None, Some(&mut staging)) }.ok()?;
        staging
    }

    /// Cierra un frame y suelta las texturas intermedias de tamaños que ya no se
    /// usan (al cambiar de tamaño la ventana hay uno nuevo por píxel).
    pub fn end_frame(&self) {
        let frame = self.0.frame.get() + 1;
        self.0.frame.set(frame);
        self.0.staging.borrow_mut().retain(|_, ring| frame - ring.used <= STAGING_IDLE_FRAMES);
    }

    /// Suelta las texturas de lectura (al parar los lienzos).
    pub fn release_unused(&self) {
        self.0.staging.borrow_mut().clear();
    }
}

fn adapter_name(device: &ID3D11Device) -> Option<String> {
    let dxgi: IDXGIDevice = device.cast().ok()?;
    // SAFETY: dispositivo DXGI válido; sólo consulta.
    let desc = unsafe { dxgi.GetAdapter().ok()?.GetDesc().ok()? };
    Some(super::from_wide(&desc.Description))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Shader mínimo: pinta cada quad (todo el destino) con el color de sus
    /// uniformes (palabras 0..4 como `float4`).
    pub(crate) const SOLID: &str = r#"
        cbuffer U : register(b0) { float4 color; float4 pad[8]; };
        float4 vs_main(uint id : SV_VertexID) : SV_Position {
            float2 p = float2((id == 1 || id == 3 || id == 4) ? 1.0 : 0.0, (id == 2 || id == 4 || id == 5) ? 1.0 : 0.0);
            return float4(p * 2.0 - 1.0, 0.0, 1.0);
        }
        float4 ps_main() : SV_Target { return color; }
    "#;

    #[test]
    fn waits_for_the_gpu_with_a_fence_not_by_polling() {
        let (device, context) = create_device().expect("dispositivo");
        assert_eq!(wait_fence(&device, &context, std::time::Duration::from_secs(2)), Some(true));
        assert!(wait_polling(&device, &context, std::time::Duration::from_secs(2)));
    }

    #[test]
    fn draws_and_reads_back() {
        let device = Device::new(SOLID).expect("dispositivo");
        assert!(!device.adapter_name().is_empty());
        let target = device.texture(Format::Bgra8, 8, 4, true).expect("textura");
        let mut uniforms = [0u32; UNIFORM_WORDS];
        // Rojo opaco (premultiplicado): en BGRA, (0, 0, 255, 255).
        uniforms[0] = 1.0f32.to_bits();
        uniforms[3] = 1.0f32.to_bits();
        assert!(device.draw(&target, [0.0, 0.0, 1.0, 1.0], &[Draw { uniforms, textures: [None; 2] }]));
        let mut out = vec![0u8; 8 * 4 * 4];
        assert!(device.read(&target, &mut out, 8 * 4));
        assert_eq!(&out[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn uploads_and_rejects_short_data() {
        let device = Device::new(SOLID).expect("dispositivo");
        let texture = device.texture(Format::R8, 4, 2, false).expect("textura");
        assert!(device.upload(&texture, &[1, 2, 3, 4, 5, 6, 7, 8], 4));
        assert!(!device.upload(&texture, &[1, 2, 3], 4));
        assert!(device.texture(Format::R8, 0, 2, false).is_none());
    }

    #[test]
    fn uploads_rows_with_padding_and_reuses_the_upload_texture() {
        let device = Device::new(SOLID).expect("dispositivo");
        let (a, b) = (device.texture(Format::R8, 3, 2, false).unwrap(), device.texture(Format::R8, 3, 2, false).unwrap());
        // Filas de 4 bytes de las que sólo cuentan 3; la última va sin relleno.
        assert!(device.upload(&a, &[1, 2, 3, 99, 4, 5, 6], 4));
        assert!(device.upload(&b, &[7, 8, 9, 99, 10, 11, 12], 4));
        let mut out = [0u8; 6];
        assert!(device.read(&a, &mut out, 3));
        assert_eq!(out, [1, 2, 3, 4, 5, 6]);
        assert!(device.read(&b, &mut out, 3));
        assert_eq!(out, [7, 8, 9, 10, 11, 12]);
        assert_eq!(device.0.staging.borrow().len(), 2, "una de subida y una de lectura para ese tamaño");
    }

    #[test]
    fn the_last_copy_arrives_without_drawing_again() {
        let device = Device::new(SOLID).expect("dispositivo");
        let target = device.texture(Format::Bgra8, 8, 4, true).expect("textura");
        let mut ring = Readback::default();
        let mut out = vec![0u8; 8 * 4 * 4];
        assert!(!device.read_pending(&mut ring, &mut out, 8 * 4), "nada encolado");
        let mut seen = false;
        for clear in [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]] {
            assert!(device.draw(&target, clear, &[]));
            seen = device.read_recent(&mut ring, &target, &mut out, 8 * 4) && out[..4] == [0, 255, 0, 255];
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !seen {
            assert!(std::time::Instant::now() < deadline, "la última imagen no llegó");
            assert_eq!(ring.pending_size(), Some((8, 4)));
            seen = device.read_pending(&mut ring, &mut out, 8 * 4) && out[..4] == [0, 255, 0, 255];
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(ring.pending_size(), None);
    }

    #[test]
    fn staging_textures_of_abandoned_sizes_are_released() {
        let device = Device::new(SOLID).expect("dispositivo");
        assert!(!device.is_lost());
        let steady = device.texture(Format::R8, 4, 4, false).unwrap();
        for width in 10..10 + 2 * STAGING_IDLE_FRAMES as usize {
            let resized = device.texture(Format::R8, width, 2, false).unwrap();
            assert!(device.upload(&resized, &vec![0; width * 2], width));
            assert!(device.upload(&steady, &[0; 16], 4));
            device.end_frame();
        }
        for _ in 0..=STAGING_IDLE_FRAMES {
            assert!(device.upload(&steady, &[0; 16], 4));
            device.end_frame();
        }
        assert_eq!(device.0.staging.borrow().len(), 1, "sólo queda el tamaño que se sigue usando");
    }

    #[test]
    fn another_device_opens_a_shared_texture_without_copying_it() {
        let compositor = Device::new(SOLID).expect("dispositivo");
        let (capture, context) = create_device().expect("dispositivo de captura");
        let (texture, surface) = shared_texture(&capture, 4, 2).expect("textura compartida");
        let pixels: Vec<u8> = (0..4 * 2 * 4).map(|i| i as u8).collect();
        // SAFETY: textura de 4×2 BGRA y filas de 16 bytes.
        unsafe { context.UpdateSubresource(&texture, 0, None, pixels.as_ptr().cast(), 16, 0) };
        assert!(wait_idle(&capture, &context, std::time::Duration::from_secs(2)));
        let opened = compositor.open_shared(&surface).expect("abrir");
        assert_eq!((opened.width, opened.height, opened.format), (4, 2, Format::Bgra8));
        let mut out = vec![0u8; pixels.len()];
        assert!(compositor.read(&opened, &mut out, 16));
        assert_eq!(out, pixels);
        assert!(shared_texture(&capture, 0, 2).is_none());
    }

    #[test]
    fn draws_into_a_shared_nv12_target_that_another_device_reads() {
        let compositor = Device::new(SOLID).expect("dispositivo");
        let target = compositor.shared_nv12(8, 4).expect("destino NV12 compartido");
        assert!(compositor.shared_nv12(7, 4).is_none(), "NV12 pide lados pares");
        let [y, cbcr] = target.planes();
        assert_eq!((y.width, y.height, cbcr.width, cbcr.height), (8, 4, 4, 2));
        let solid = |r: f32, g: f32| {
            let mut uniforms = [0u32; UNIFORM_WORDS];
            uniforms[0] = r.to_bits();
            uniforms[1] = g.to_bits();
            uniforms[3] = 1.0f32.to_bits();
            [Draw { uniforms, textures: [None; 2] }]
        };
        assert!(compositor.draw(y, [0.0; 4], &solid(1.0, 0.0)));
        assert!(compositor.draw(cbcr, [0.0; 4], &solid(0.0, 1.0)));
        assert!(compositor.finish_shared());
        let mut out = [0u8; 8];
        assert!(!compositor.read(y, &mut out, 8), "un plano de NV12 no se lee como textura de un plano");

        let frame = target.frame().expect("frame");
        assert!(!target.is_free(), "el frame la retiene");
        let surface = frame.gpu_surface().expect("en la GPU");
        assert_eq!(surface.id(), target.id());
        let (encoder, context) = create_device().expect("dispositivo del codificador");
        let texture = open_texture(&encoder, surface).expect("abrir");
        let cpu = Nv12Reader::default().read(&encoder, &context, &texture).expect("leer");
        let lock = cpu.lock_read().unwrap();
        assert!(lock.plane(0).unwrap().row(3, 8).iter().all(|&v| v == 255));
        assert_eq!(lock.plane(1).unwrap().row(1, 8), &[0, 255, 0, 255, 0, 255, 0, 255]);
        assert_eq!(compositor.open_shared_nv12(surface).map(|p| (p[1].width, p[1].height)), Some((4, 2)));
        assert!(compositor.open_shared(surface).is_none(), "no es BGRA");
        drop(frame);
        assert!(target.is_free());
    }

    fn solid(r: f32, g: f32, b: f32) -> [Draw<'static>; 1] {
        let mut uniforms = [0u32; UNIFORM_WORDS];
        uniforms[0] = r.to_bits();
        uniforms[1] = g.to_bits();
        uniforms[2] = b.to_bits();
        uniforms[3] = 1.0f32.to_bits();
        [Draw { uniforms, textures: [None; 2] }]
    }

    #[test]
    fn another_device_waits_on_its_gpu_for_a_frame_handed_over_unfinished() {
        let compositor = Device::new(SOLID).expect("dispositivo");
        let target = compositor.shared_nv12(8, 4).expect("destino NV12 compartido");
        let [y, cbcr] = target.planes();
        assert!(compositor.draw(y, [0.0; 4], &solid(1.0, 0.0, 0.0)));
        assert!(compositor.draw(cbcr, [0.0; 4], &solid(0.0, 1.0, 0.0)));
        // Sin esperar en la CPU: el frame lleva el punto de la fence.
        let ready = compositor.signal().expect("fence compartida");
        let frame = target.frame().unwrap().with_gpu_ready(ready.clone()).expect("frame de GPU");
        assert_eq!(frame.gpu_ready().map(GpuReady::value), Some(ready.value()));
        assert!(compositor.wait_ready(&frame), "los frames propios ya van en orden");

        let (encoder, context) = create_device().expect("dispositivo del codificador");
        let mut fences = OpenedFences::default();
        assert!(fences.wait(&encoder, &context, &frame));
        assert!(fences.wait(&encoder, &context, &frame), "la fence abierta se reutiliza");
        assert_eq!(fences.0.len(), 1);
        let texture = open_texture(&encoder, frame.gpu_surface().unwrap()).expect("abrir");
        let cpu = Nv12Reader::default().read(&encoder, &context, &texture).expect("leer");
        let lock = cpu.lock_read().unwrap();
        assert!(lock.plane(0).unwrap().row(3, 8).iter().all(|&v| v == 255));
        assert_eq!(lock.plane(1).unwrap().row(1, 8), &[0, 255, 0, 255, 0, 255, 0, 255]);
        assert!(compositor.completed().unwrap() >= ready.value(), "la lectura esperó a la señal");
        // Un frame sin punto de fence ya estaba terminado.
        assert!(fences.wait(&encoder, &context, &target.frame().unwrap()));
    }

    #[test]
    fn reads_the_latest_finished_copy_without_waiting() {
        let device = Device::new(SOLID).expect("dispositivo");
        let target = device.texture(Format::Bgra8, 8, 4, true).expect("textura");
        let mut ring = Readback::default();
        let mut out = vec![0u8; 8 * 4 * 4];
        // Lee hasta ver `expected` (la GPU termina en algún momento; no se espera dentro).
        let mut read_until = |device: &Device, ring: &mut Readback, expected: [u8; 4]| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if device.read_recent(ring, &target, &mut out, 8 * 4) && out[..4] == expected {
                    assert!(ring.ring.pending.len() <= STAGING_RING);
                    return true;
                }
                std::thread::yield_now();
            }
            false
        };
        assert!(device.draw(&target, [0.0; 4], &solid(1.0, 0.0, 0.0)));
        assert!(read_until(&device, &mut ring, [0, 0, 255, 255]), "rojo en BGRA");
        assert!(device.draw(&target, [0.0; 4], &solid(0.0, 0.0, 1.0)));
        assert!(read_until(&device, &mut ring, [255, 0, 0, 255]), "luego azul");
        assert!(ring.ring.textures.len() <= STAGING_RING);
        let small = device.texture(Format::Bgra8, 4, 2, true).unwrap();
        assert!(!device.read_recent(&mut ring, &small, &mut [0u8; 3], 16), "destino corto");
    }
}
