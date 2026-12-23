//! Lectura de archivos de vídeo y audio con
//! `IMFSourceReader`. El vídeo sale en NV12 (ya girado si
//! se grabó en vertical) y el audio en PCM float32 intercalado.

use super::cm::{Content, Time};
use super::com::Mta;
use super::cv::{BufferPool, ColorMatrix, PixelBufferMut, format};
use super::mf::Runtime;
use std::cell::{Cell, RefCell};
use std::time::Duration;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{GUID, HSTRING};

pub use super::cm::Sample;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const HNS_PER_SECOND: f64 = 1e7;

/// Archivo audiovisual. Si no se puede abrir, su duración es NaN y `reader`
/// devuelve el error.
pub struct Asset {
    path: String,
    duration: f64,
    has_audio: bool,
}

impl Asset {
    pub fn open(path: &str) -> Self {
        let probed = Source::open(path, false).ok().map(|source| (source.duration_secs(), source.has_stream(AUDIO)));
        let (duration, has_audio) = probed.unwrap_or((f64::NAN, false));
        Self { path: path.to_string(), duration, has_audio }
    }

    /// Duración en segundos (NaN si se desconoce).
    pub fn duration_secs(&self) -> f64 {
        self.duration
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Una pasada desde `start` (posición en el archivo), con imagen sólo si
    /// `with_video` y el audio convertido a `audio_rate` Hz y `channels` canales.
    pub fn reader(&self, start: Duration, with_video: bool, audio_rate: u32, channels: u32) -> Result<Reader, String> {
        if !(8_000..=384_000).contains(&audio_rate) || !(1..=8).contains(&channels) {
            return Err("Formato PCM fuera de rango".into());
        }
        let source = Source::open(&self.path, true)?;
        let video = if with_video && source.has_stream(VIDEO) { Some(source.video_output()?) } else { None };
        let audio = source.has_stream(AUDIO) && source.audio_output(audio_rate, channels);
        // SAFETY: lector propio.
        unsafe {
            source.reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).map_err(text)?;
            if video.is_some() {
                source.reader.SetStreamSelection(VIDEO, true).map_err(text)?;
            }
            if audio {
                source.reader.SetStreamSelection(AUDIO, true).map_err(text)?;
            }
        }
        if !start.is_zero() {
            source.seek(start)?;
        }
        Ok(Reader {
            source,
            video: video.map(RefCell::new),
            audio: audio.then_some(channels as usize),
            ended: [Cell::new(false), Cell::new(false)],
            error: RefCell::new(None),
        })
    }
}

/// Una pasada de lectura por el archivo. Se usa en el hilo que la creó.
pub struct Reader {
    source: Source,
    video: Option<RefCell<Geometry>>,
    /// Canales del audio, si se lee.
    audio: Option<usize>,
    /// Vídeo y audio terminados.
    ended: [Cell<bool>; 2],
    error: RefCell<Option<String>>,
}

impl Reader {
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    /// Siguiente fotograma (`None` al acabar o sin vídeo).
    pub fn next_video(&self) -> Option<Sample> {
        let geometry = self.video.as_ref()?;
        loop {
            let (sample, pts) = self.read(VIDEO, 0)?;
            if let Some(image) = geometry.borrow().copy(&sample) {
                return Some(Sample { pts, content: Content::Video(image) });
            }
            // No encaja con la geometría conocida: se relee y se salta este fotograma.
            if let Ok(fresh) = self.source.geometry() {
                *geometry.borrow_mut() = fresh;
            }
        }
    }

    /// Siguiente bloque de audio (`None` al acabar o sin audio).
    pub fn next_audio(&self) -> Option<Sample> {
        let channels = self.audio?;
        let (sample, pts) = self.read(AUDIO, 1)?;
        let pcm = read_f32(&sample)?;
        Some(Sample { pts, content: Content::Audio { pcm, channels } })
    }

    /// Termina la pasada y devuelve el error si falló.
    pub fn finish(&self) -> Option<String> {
        self.error.borrow_mut().take()
    }

    /// Siguiente muestra de `stream`; `ended` es su índice en `self.ended`.
    fn read(&self, stream: u32, ended: usize) -> Option<(IMFSample, Time)> {
        if self.ended[ended].get() {
            return None;
        }
        loop {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            // SAFETY: lectura síncrona del lector propio; las salidas son locales.
            let read = unsafe {
                self.source.reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))
            };
            let flags = flags as i32;
            if let Err(e) = &read {
                self.fail(e.to_string());
            } else if flags & MF_SOURCE_READERF_ERROR.0 != 0 {
                self.fail("error de lectura del archivo".into());
            }
            if read.is_err() || flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0 {
                self.ended[ended].set(true);
                return None;
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0
                && let Some(geometry) = &self.video
                && stream == VIDEO
            {
                match self.source.geometry() {
                    Ok(fresh) => *geometry.borrow_mut() = fresh,
                    Err(e) => {
                        self.fail(e);
                        self.ended[ended].set(true);
                        return None;
                    }
                }
            }
            // Sin muestra: huecos del archivo (`STREAMTICK`); se sigue leyendo.
            if let Some(sample) = sample {
                return Some((sample, Time(time)));
            }
        }
    }

    fn fail(&self, error: String) {
        self.error.borrow_mut().get_or_insert(error);
    }
}

/// Tamaño de presentación del vídeo de un archivo (ya girado si se grabó en vertical).
pub fn video_display_size(path: &str) -> Option<(f32, f32)> {
    let source = Source::open(path, false).ok()?;
    // SAFETY: lector propio.
    let native = unsafe { source.reader.GetNativeMediaType(VIDEO, 0) }.ok()?;
    let (width, height) = visible_size(&native)?;
    let (num, den) = ratio(&native, &MF_MT_PIXEL_ASPECT_RATIO).filter(|&(n, d)| n > 0 && d > 0).unwrap_or((1, 1));
    let width = width as f32 * num as f32 / den as f32;
    let (width, height) = if quarter_turns(&native) % 2 == 1 { (height as f32, width) } else { (width, height as f32) };
    (width > 0.0 && height > 0.0).then_some((width, height))
}

/// Lector de Media Foundation abierto sobre un archivo.
struct Source {
    reader: IMFSourceReader,
    // Después del lector: se sueltan en este orden.
    _gpu: Option<IMFDXGIDeviceManager>,
    _runtime: Runtime,
    _mta: Mta,
}

impl Source {
    /// `decode`: con conversión a NV12 / PCM (para leer); sin ella basta para
    /// consultar formatos y duración.
    fn open(path: &str, decode: bool) -> Result<Self, String> {
        if path.is_empty() {
            return Err("ruta vacía".into());
        }
        let mta = Mta::acquire().map_err(text)?;
        let runtime = Runtime::start().ok_or("Media Foundation no está disponible")?;
        let gpu = if decode { gpu_decoding() } else { None };
        // SAFETY: atributos recién creados; la ruta vive toda la llamada.
        let reader = unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 3).map_err(text)?;
            let attributes = attributes.ok_or("sin atributos")?;
            if decode {
                attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1).map_err(text)?;
            }
            if let Some(manager) = &gpu {
                attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, manager).map_err(text)?;
                attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1).map_err(text)?;
            }
            MFCreateSourceReaderFromURL(&HSTRING::from(path), &attributes).map_err(|e| format!("{path}: {e}"))?
        };
        Ok(Self { reader, _gpu: gpu, _runtime: runtime, _mta: mta })
    }

    fn has_stream(&self, stream: u32) -> bool {
        // SAFETY: lector propio.
        unsafe { self.reader.GetNativeMediaType(stream, 0) }.is_ok()
    }

    fn duration_secs(&self) -> f64 {
        // SAFETY: lector propio; el PROPVARIANT de la duración es un VT_UI8 sin memoria propia.
        unsafe {
            let Ok(value) =
                self.reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            else {
                return f64::NAN;
            };
            value.Anonymous.Anonymous.Anonymous.uhVal as f64 / HNS_PER_SECOND
        }
    }

    fn seek(&self, start: Duration) -> Result<(), String> {
        let hns = i64::try_from(start.as_nanos() / 100).map_err(|_| "Posición fuera de rango")?;
        let position = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_I8,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 { hVal: hns },
                }),
            },
        };
        // SAFETY: lector propio; GUID_NULL = posición en unidades de 100 ns.
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &position) }.map_err(text)
    }

    /// Pide NV12 al lector y devuelve su geometría.
    fn video_output(&self) -> Result<Geometry, String> {
        // SAFETY: tipo recién creado; lector propio.
        unsafe {
            let output = MFCreateMediaType().map_err(text)?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(text)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(text)?;
            self.reader.SetCurrentMediaType(VIDEO, None, &output).map_err(|e| format!("vídeo a NV12: {e}"))?;
        }
        self.geometry()
    }

    /// Pide PCM float32 a `rate` Hz y `channels` canales. `false` si el
    /// archivo no lo admite (se reproduce sin audio).
    fn audio_output(&self, rate: u32, channels: u32) -> bool {
        // SAFETY: tipo recién creado; lector propio.
        let result = unsafe {
            (|| {
                let output = MFCreateMediaType()?;
                output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
                output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
                output.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 4)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, channels * 4 * rate)?;
                self.reader.SetCurrentMediaType(AUDIO, None, &output)
            })()
        };
        result.inspect_err(|e| log::warn!("El audio del vídeo no se puede convertir a PCM: {e}")).is_ok()
    }

    /// Geometría del NV12 que entrega el lector ahora.
    fn geometry(&self) -> Result<Geometry, String> {
        // SAFETY: lector propio.
        let (current, native) = unsafe {
            (self.reader.GetCurrentMediaType(VIDEO).map_err(text)?, self.reader.GetNativeMediaType(VIDEO, 0).ok())
        };
        let (rows_width, rows) = ratio(&current, &MF_MT_FRAME_SIZE).ok_or("vídeo sin tamaño")?;
        let (width, height) = visible_size(&current).ok_or("vídeo sin tamaño")?;
        // NV12 necesita lados pares.
        let (width, height) = (width & !1, height & !1);
        // SAFETY: lectura de atributos del tipo.
        let (stride, matrix) = unsafe {
            let stride = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs()).unwrap_or(rows_width);
            let matrix = match current.GetUINT32(&MF_MT_YUV_MATRIX) {
                Ok(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => ColorMatrix::Bt601,
                Ok(_) => ColorMatrix::Bt709,
                Err(_) if height < 720 => ColorMatrix::Bt601,
                Err(_) => ColorMatrix::Bt709,
            };
            (stride.max(rows_width), matrix)
        };
        // El lector no gira: se gira al copiar.
        let turns = native.as_ref().map_or(0, quarter_turns);
        let (out_w, out_h) = if turns % 2 == 1 { (height, width) } else { (width, height) };
        let pool = BufferPool::new(out_w, out_h, format::NV12_VIDEO_RANGE, matrix).ok_or("sin buffers de vídeo")?;
        Ok(Geometry { width, height, stride, rows, turns, pool })
    }
}

/// Cómo copiar los fotogramas que entrega el lector.
struct Geometry {
    /// Tamaño visible (par).
    width: u32,
    height: u32,
    /// Paso y filas del plano Y en memoria (puede haber relleno abajo).
    stride: u32,
    rows: u32,
    /// Cuartos de vuelta en sentido horario para mostrarlo derecho.
    turns: u32,
    pool: BufferPool,
}

impl Geometry {
    fn copy(&self, sample: &IMFSample) -> Option<super::cv::PixelBuffer> {
        let mut out = self.pool.next_mut()?;
        // SAFETY: el búfer se lee sólo entre `Lock` y `Unlock`, con la longitud que devuelve.
        let copied = unsafe {
            let buffer = sample.ConvertToContiguousBuffer().ok()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0;
            buffer.Lock(&mut data, None, Some(&mut len)).ok()?;
            let layout = Layout { stride: self.stride as usize, rows: self.rows as usize };
            let src = if data.is_null() { &[][..] } else { std::slice::from_raw_parts(data, len as usize) };
            let copied = copy_nv12(src, layout, (self.width as usize, self.height as usize), self.turns, &mut out);
            let _ = buffer.Unlock();
            copied
        };
        copied.then(|| out.into_shared())
    }
}

/// Disposición en memoria de un NV12 contiguo: planos Y y UV con el mismo
/// paso; el UV empieza tras `rows` filas.
#[derive(Clone, Copy)]
struct Layout {
    stride: usize,
    rows: usize,
}

/// Copia la parte visible (`width`×`height`) de un NV12 girándola `turns`
/// cuartos de vuelta en sentido horario. `out` ya tiene el tamaño girado.
fn copy_nv12(src: &[u8], layout: Layout, (width, height): (usize, usize), turns: u32, out: &mut PixelBufferMut) -> bool {
    let Layout { stride, rows } = layout;
    if stride < width || rows < height || src.len() < stride * rows + stride * height / 2 {
        return false;
    }
    let Some(mut lock) = out.lock() else { return false };
    // Plano Y en bytes; plano UV en pares de bytes (Cb, Cr) de medio tamaño.
    for (index, offset, size, elem) in [(0, 0, (width, height), 1), (1, stride * rows, (width / 2, height / 2), 2)] {
        let Some(plane) = lock.plane_mut(index) else { return false };
        let source = PlaneRef { data: &src[offset..], stride, size, elem };
        if !rotate_plane(&source, turns, plane.data, plane.stride) {
            return false;
        }
    }
    true
}

struct PlaneRef<'a> {
    data: &'a [u8],
    stride: usize,
    /// Tamaño en elementos de `elem` bytes.
    size: (usize, usize),
    elem: usize,
}

fn rotate_plane(src: &PlaneRef, turns: u32, dst: &mut [u8], dst_stride: usize) -> bool {
    let (w, h) = src.size;
    let e = src.elem;
    let (dw, dh) = if turns % 2 == 1 { (h, w) } else { (w, h) };
    if dst_stride < dw * e || dst.len() < dst_stride * dh {
        return false;
    }
    for y in 0..dh {
        let row = &mut dst[y * dst_stride..][..dw * e];
        if turns.is_multiple_of(4) {
            row.copy_from_slice(&src.data[y * src.stride..][..w * e]);
            continue;
        }
        for x in 0..dw {
            let (sx, sy) = match turns % 4 {
                1 => (y, h - 1 - x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (w - 1 - y, x),
            };
            let at = sy * src.stride + sx * e;
            row[x * e..][..e].copy_from_slice(&src.data[at..at + e]);
        }
    }
    true
}

/// PCM float32 de una muestra de audio.
fn read_f32(sample: &IMFSample) -> Option<Vec<f32>> {
    // SAFETY: el búfer se lee sólo entre `Lock` y `Unlock`, con la longitud que devuelve.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer().ok()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut data, None, Some(&mut len)).ok()?;
        let pcm = if data.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(data, len as usize)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_ne_bytes(*bytes))
                .collect()
        };
        let _ = buffer.Unlock();
        Some(pcm)
    }
}

/// Par empaquetado en un atributo de 64 bits (tamaño, fps, proporción).
fn ratio(media_type: &IMFMediaType, key: &GUID) -> Option<(u32, u32)> {
    // SAFETY: lectura de un atributo del tipo.
    let packed = unsafe { media_type.GetUINT64(key) }.ok()?;
    Some(((packed >> 32) as u32, packed as u32))
}

/// Tamaño visible: la apertura mínima si la hay (los H.264 de 1080 filas
/// se decodifican en 1088), si no el tamaño del fotograma.
fn visible_size(media_type: &IMFMediaType) -> Option<(u32, u32)> {
    let mut area = MFVideoArea::default();
    // SAFETY: `area` es un MFVideoArea y el blob se copia con su tamaño.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), std::mem::size_of::<MFVideoArea>())
    };
    // SAFETY: lectura de un atributo del tipo en un búfer de su tamaño.
    let aperture = unsafe { media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) }.is_ok();
    let (width, height) = if aperture && area.Area.cx > 0 && area.Area.cy > 0 {
        (area.Area.cx as u32, area.Area.cy as u32)
    } else {
        ratio(media_type, &MF_MT_FRAME_SIZE)?
    };
    (width > 0 && height > 0).then_some((width, height))
}

/// Cuartos de vuelta en sentido horario para mostrar derecho el vídeo
/// (comprobado con ffmpeg: un vídeo con 270° se muestra con 3 cuartos de vuelta).
fn quarter_turns(media_type: &IMFMediaType) -> u32 {
    // SAFETY: lectura de un atributo del tipo.
    let degrees = unsafe { media_type.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0);
    (degrees / 90) % 4
}

/// Dispositivo para que el lector decodifique con la GPU. Por software un
/// vídeo de 1080p a 30 fps cuesta ~45 % de un núcleo; así casi nada (los
/// frames se siguen leyendo en NV12 desde la CPU). `None`: por software.
fn gpu_decoding() -> Option<IMFDXGIDeviceManager> {
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
        ID3D11Multithread,
    };
    use windows::core::Interface as _;
    let mut device = None;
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
            None,
        )
        .ok()?;
    }
    let device = device?;
    super::gpu_priority::raise(&device);
    let (mut token, mut manager) = (0, None);
    // SAFETY: dispositivo propio; Media Foundation lo usa desde sus hilos, de
    // ahí la protección multihilo. El gestor recibe el dispositivo con su token.
    unsafe {
        // Devuelve si ya estaba protegido: da igual.
        let _ = device.cast::<ID3D11Multithread>().ok()?.SetMultithreadProtected(true);
        MFCreateDXGIDeviceManager(&mut token, &mut manager).ok()?;
        let manager = manager?;
        manager.ResetDevice(&device, token).ok()?;
        Some(manager)
    }
}

fn text(e: windows::core::Error) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests;
