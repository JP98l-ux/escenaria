//! Buffers de imagen: `Vec<u8>` por plano en la CPU o una textura
//! compartida de la GPU que otro dispositivo abre sin copiarla
//! (`PixelBuffer::gpu_surface`): la captura de pantalla (BGRA) para el
//! compositor y la salida del compositor (NV12) para el codificador.
//!
//! Lectura: un `PixelBuffer` es inmutable y se comparte con `Arc`.
//! Escritura: sólo sobre un `PixelBufferMut`, que es la única referencia al
//! buffer; al terminar se convierte en `PixelBuffer` para publicarlo.

use std::sync::Arc;

/// Formatos de píxel (FourCC).
pub mod format {
    /// BGRA de 8 bits por canal, un solo plano.
    pub const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
    /// NV12 en rango vídeo (luma 16–235): plano Y y plano CbCr intercalado.
    pub const NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");
    /// NV12 en rango completo (0–255).
    pub const NV12_FULL_RANGE: u32 = u32::from_be_bytes(*b"420f");
    /// Un componente de 8 bits (máscaras).
    pub const ONE_COMPONENT_8: u32 = u32::from_be_bytes(*b"L008");
}

/// Lado máximo aceptado.
const MAX_SIDE: u32 = 16384;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

#[derive(Debug)]
struct PlaneData {
    data: Vec<u8>,
    stride: usize,
    width: usize,
    height: usize,
}

#[derive(Debug)]
struct Frame {
    width: usize,
    height: usize,
    pixel_format: u32,
    matrix: ColorMatrix,
    /// Vacío si la imagen sólo está en la GPU (`gpu`).
    planes: Vec<PlaneData>,
    gpu: Option<GpuImage>,
}

/// Imagen (BGRA o NV12) que vive en una textura compartida de la GPU.
#[derive(Debug)]
struct GpuImage {
    surface: Arc<SharedSurface>,
    /// Si la imagen era negra la última vez que se miró en la CPU (no se mira en cada frame).
    black: Option<bool>,
    /// Cuándo termina la GPU de escribirla. `None`: ya estaba terminada al entregarse.
    ready: Option<GpuReady>,
}

/// Fence de la GPU que otro dispositivo D3D11 del mismo adaptador puede abrir
/// con su handle NT. La crea quien escribe las texturas compartidas.
#[derive(Debug)]
pub struct SharedFence {
    id: u64,
    handle: windows::Win32::Foundation::HANDLE,
}

// SAFETY: un handle NT se puede usar y cerrar desde cualquier hilo.
unsafe impl Send for SharedFence {}
unsafe impl Sync for SharedFence {}

impl SharedFence {
    /// Se queda con `handle` y lo cierra al soltarse.
    pub(crate) fn new(handle: windows::Win32::Foundation::HANDLE) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), handle }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn handle(&self) -> windows::Win32::Foundation::HANDLE {
        self.handle
    }
}

impl Drop for SharedFence {
    fn drop(&mut self) {
        // SAFETY: handle propio, creado con la fence; se cierra una vez.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
    }
}

/// Un frame en la GPU está terminado cuando `fence` llega a `value`. Quien lo
/// lee desde otro dispositivo pone esa espera en su cola de la GPU, sin
/// bloquear su hilo.
#[derive(Clone, Debug)]
pub struct GpuReady {
    fence: Arc<SharedFence>,
    value: u64,
}

impl GpuReady {
    pub(crate) fn new(fence: Arc<SharedFence>, value: u64) -> Self {
        Self { fence, value }
    }

    pub(crate) fn fence(&self) -> &SharedFence {
        &self.fence
    }

    pub fn value(&self) -> u64 {
        self.value
    }
}

/// Textura de la GPU que otro dispositivo D3D11 del mismo adaptador puede
/// abrir con su handle NT. La crea quien captura; el compositor la abre.
#[derive(Debug)]
pub struct SharedSurface {
    id: u64,
    handle: windows::Win32::Foundation::HANDLE,
}

// SAFETY: un handle NT se puede usar y cerrar desde cualquier hilo.
unsafe impl Send for SharedSurface {}
unsafe impl Sync for SharedSurface {}

impl SharedSurface {
    /// Se queda con `handle` y lo cierra al soltarse.
    pub(crate) fn new(handle: windows::Win32::Foundation::HANDLE) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        // Identifica la textura en las cachés del compositor (un handle se puede reutilizar).
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), handle }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn handle(&self) -> windows::Win32::Foundation::HANDLE {
        self.handle
    }
}

impl Drop for SharedSurface {
    fn drop(&mut self) {
        // SAFETY: handle propio, abierto al crear la textura; se cierra una vez.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
    }
}

impl Frame {
    /// Reserva los planos del formato. `None` si el formato no se conoce o el
    /// tamaño no es válido.
    fn alloc(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return None;
        }
        let (w, h) = (width as usize, height as usize);
        let plane = |stride: usize, width: usize, height: usize| PlaneData {
            data: vec![0; stride * height],
            stride,
            width,
            height,
        };
        let planes = match pixel_format {
            format::BGRA => vec![plane(w * 4, w, h)],
            format::ONE_COMPONENT_8 => vec![plane(w, w, h)],
            format::NV12_VIDEO_RANGE | format::NV12_FULL_RANGE => {
                // El plano CbCr tiene la mitad de muestras en cada eje, dos bytes cada una.
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                vec![plane(w, w, h), plane(cw * 2, cw, ch)]
            }
            _ => return None,
        };
        Some(Self { width: w, height: h, pixel_format, matrix, planes, gpu: None })
    }

    fn is_planar(&self) -> bool {
        self.planes.len() > 1
    }
}

/// Buffer inmutable con conteo de referencias, compartible entre hilos.
#[derive(Clone, Debug)]
pub struct PixelBuffer(Arc<Frame>);

impl PartialEq for PixelBuffer {
    /// Igualdad de identidad.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PixelBuffer {}

impl PixelBuffer {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn pixel_format(&self) -> u32 {
        self.0.pixel_format
    }

    pub fn is_planar(&self) -> bool {
        self.0.is_planar()
    }

    pub fn is_bt601(&self) -> bool {
        self.0.matrix == ColorMatrix::Bt601
    }

    /// Los buffers de Windows siempre se etiquetan BT.709/sRGB.
    pub fn is_p3(&self) -> bool {
        false
    }

    /// Los planos en la CPU. `None` si la imagen sólo está en la GPU
    /// (`gpu_surface`); con memoria de la CPU nunca falla.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        self.0.gpu.is_none().then_some(ReadLock { frame: &self.0 })
    }

    /// Imagen BGRA (`width`×`height`) en una textura compartida, sin copia en
    /// la CPU. `black`: lo que se vio la última vez que se miró en la CPU.
    pub(crate) fn from_gpu(surface: Arc<SharedSurface>, width: usize, height: usize, black: Option<bool>) -> Option<Self> {
        Self::gpu_image(surface, width, height, format::BGRA, black)
    }

    /// Imagen NV12 en rango vídeo BT.709 (`width`×`height`, lados pares) en una
    /// textura compartida: la salida del compositor para el codificador.
    pub(crate) fn from_gpu_nv12(surface: Arc<SharedSurface>, width: usize, height: usize) -> Option<Self> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return None;
        }
        Self::gpu_image(surface, width, height, format::NV12_VIDEO_RANGE, None)
    }

    fn gpu_image(surface: Arc<SharedSurface>, width: usize, height: usize, pixel_format: u32, black: Option<bool>) -> Option<Self> {
        if !(1..=MAX_SIDE as usize).contains(&width) || !(1..=MAX_SIDE as usize).contains(&height) {
            return None;
        }
        Some(Self(Arc::new(Frame {
            width,
            height,
            pixel_format,
            matrix: ColorMatrix::Bt709,
            planes: Vec::new(),
            gpu: Some(GpuImage { surface, black, ready: None }),
        })))
    }

    /// El mismo frame de la GPU, que estará terminado cuando se cumpla `ready`
    /// (se entrega sin esperar a que la GPU acabe de escribirlo). `None` si
    /// la imagen está en la CPU.
    pub fn with_gpu_ready(&self, ready: GpuReady) -> Option<Self> {
        let gpu = self.0.gpu.as_ref()?;
        Some(Self(Arc::new(Frame {
            width: self.0.width,
            height: self.0.height,
            pixel_format: self.0.pixel_format,
            matrix: self.0.matrix,
            planes: Vec::new(),
            gpu: Some(GpuImage { surface: gpu.surface.clone(), black: gpu.black, ready: Some(ready) }),
        })))
    }

    /// Hasta cuándo escribe la GPU este frame, si se entregó sin terminar.
    pub fn gpu_ready(&self) -> Option<&GpuReady> {
        self.0.gpu.as_ref()?.ready.as_ref()
    }

    /// La textura compartida, si la imagen vive en la GPU.
    pub fn gpu_surface(&self) -> Option<&SharedSurface> {
        self.0.gpu.as_ref().map(|gpu| &*gpu.surface)
    }

    /// Para imágenes en la GPU: si era negra la última vez que se miró (no
    /// en este mismo frame). `None` si no se sabe o si está en la CPU.
    pub fn black_hint(&self) -> Option<bool> {
        self.0.gpu.as_ref()?.black
    }
}

/// Plano de un buffer: `data` cubre `stride * height` bytes.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    /// Los primeros `len` bytes de la fila `y` (menos si no caben).
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start.saturating_add(len.min(self.stride)).min(self.data.len());
        &self.data[start..end]
    }
}

/// Plano de un buffer para escribir: `data` cubre `stride * height` bytes.
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Acceso de lectura a los planos de un buffer.
pub struct ReadLock<'a> {
    frame: &'a Frame,
}

impl ReadLock<'_> {
    /// El plano `index` (0 en buffers no planares).
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let p = self.frame.planes.get(index)?;
        Some(Plane { data: &p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Buffer recién creado del que no existe ninguna otra referencia: el único
/// que se puede escribir.
#[derive(Debug)]
pub struct PixelBufferMut(Frame);

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        Some(WriteLock { frame: &mut self.0 })
    }

    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(Arc::new(self.0))
    }
}

/// Acceso de escritura a los planos de un `PixelBufferMut`.
pub struct WriteLock<'a> {
    frame: &'a mut Frame,
}

impl WriteLock<'_> {
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        let p = self.frame.planes.get_mut(index)?;
        Some(PlaneMut { data: &mut p.data, stride: p.stride, width: p.width, height: p.height })
    }
}

/// Fábrica de buffers de un tamaño y formato fijos.
///
/// Todavía no recicla memoria: cada buffer es una reserva nueva. Se medirá
/// cuando el compositor de Windows produzca frames de verdad.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    pixel_format: u32,
    matrix: ColorMatrix,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        // Valida tamaño y formato una vez, al crear el pool.
        Frame::alloc(width, height, pixel_format, matrix)?;
        Some(Self { width, height, pixel_format, matrix })
    }

    pub fn release_unused(&self) {}

    pub fn next(&self) -> Option<PixelBuffer> {
        self.next_mut().map(PixelBufferMut::into_shared)
    }

    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        Frame::alloc(self.width, self.height, self.pixel_format, self.matrix).map(PixelBufferMut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_has_half_size_chroma_plane() {
        let pool = BufferPool::new(5, 3, format::NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        let buffer = pool.next().unwrap();
        let lock = buffer.lock_read().unwrap();
        let chroma = lock.plane(1).unwrap();
        assert_eq!((chroma.width, chroma.height, chroma.stride), (3, 2, 6));
        assert!(lock.plane(2).is_none());
    }

    #[test]
    fn rejects_unknown_format_and_bad_sizes() {
        assert!(BufferPool::new(16, 16, 0, ColorMatrix::Bt709).is_none());
        assert!(BufferPool::new(0, 16, format::BGRA, ColorMatrix::Bt709).is_none());
        assert!(BufferPool::new(MAX_SIDE + 1, 16, format::BGRA, ColorMatrix::Bt709).is_none());
    }

    #[test]
    fn written_pixels_are_visible_after_sharing() {
        let pool = BufferPool::new(2, 2, format::BGRA, ColorMatrix::Bt709).unwrap();
        let mut buffer = pool.next_mut().unwrap();
        buffer.lock().unwrap().plane_mut(0).unwrap().data[0] = 200;
        let shared = buffer.into_shared();
        assert_eq!(shared.lock_read().unwrap().plane(0).unwrap().row(0, 4), &[200, 0, 0, 0]);
        assert_eq!(shared.clone(), shared);
    }

    #[test]
    fn gpu_images_have_no_cpu_planes() {
        let surface = Arc::new(SharedSurface::new(windows::Win32::Foundation::HANDLE::default()));
        let id = surface.id();
        let frame = PixelBuffer::from_gpu(surface.clone(), 1920, 1080, Some(true)).unwrap();
        assert!(frame.lock_read().is_none());
        assert_eq!((frame.width(), frame.height(), frame.pixel_format()), (1920, 1080, format::BGRA));
        assert_eq!(frame.gpu_surface().map(SharedSurface::id), Some(id));
        assert_eq!(frame.black_hint(), Some(true));
        assert!(PixelBuffer::from_gpu(surface.clone(), 0, 1080, None).is_none());
        let nv12 = PixelBuffer::from_gpu_nv12(surface.clone(), 1280, 720).unwrap();
        assert_eq!(nv12.pixel_format(), format::NV12_VIDEO_RANGE);
        assert!(nv12.lock_read().is_none() && nv12.black_hint().is_none());
        assert!(PixelBuffer::from_gpu_nv12(surface, 1281, 720).is_none(), "NV12 pide lados pares");
        let cpu = BufferPool::new(2, 2, format::BGRA, ColorMatrix::Bt709).unwrap().next().unwrap();
        assert!(cpu.gpu_surface().is_none() && cpu.black_hint().is_none() && cpu.lock_read().is_some());
    }
}
