//! Cámaras con Media Foundation: enumeración y lectura en NV12 con
//! `IMFSourceReader` (que decodifica MJPG y convierte YUY2 si hace falta).

use super::com::Com;
use super::cv::{BufferPool, ColorMatrix, PixelBuffer, PixelBufferMut, format};
use super::mf::Runtime;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface, PWSTR};

/// Cuánto espera `Drop` a que el hilo termine (una lectura dura un frame).
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
/// Tolerancia al comparar fps (29,97 cuenta como 30).
const FPS_TOLERANCE: f64 = 0.5;
const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Una cámara conectada. `id` es su enlace simbólico (estable mientras siga
/// en el mismo puerto).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Camera {
    pub id: String,
    pub name: String,
}

/// Qué pide el lienzo: la cámara elige el formato más cercano.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub canvas_height: u32,
    pub fps: u32,
}

/// Cámaras conectadas, en el orden del sistema.
pub fn cameras() -> Vec<Camera> {
    let _com = Com::init();
    let Some(_runtime) = Runtime::start() else { return Vec::new() };
    devices()
        .iter()
        .filter_map(|device| {
            Some(Camera {
                id: string_attribute(device, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?,
                name: string_attribute(device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?,
            })
        })
        .collect()
}

/// Lectura de una cámara en su propio hilo; se para al soltarla.
pub struct CameraStream {
    alive: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    finished: Option<mpsc::Receiver<()>>,
}

impl CameraStream {
    /// Abre la cámara `id` y entrega cada frame (NV12) a `on_frame` desde su hilo.
    pub fn start(id: &str, options: Options, on_frame: impl FnMut(PixelBuffer) + Send + 'static) -> Result<Self, String> {
        let alive = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let (opened_tx, opened_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let (id, alive2, stop2) = (id.to_string(), alive.clone(), stop.clone());
        std::thread::Builder::new()
            .name("escenaria-camera".into())
            .spawn(move || {
                let _com = Com::init();
                let opened = Runtime::start()
                    .ok_or_else(|| "Media Foundation no está disponible".to_string())
                    .and_then(|runtime| Ok((runtime, Reader::open(&id, options)?)));
                match opened {
                    Ok((_runtime, mut reader)) => {
                        let _ = opened_tx.send(Ok(()));
                        if let Err(e) = reader.run(&stop2, on_frame) {
                            log::warn!("La cámara dejó de entregar frames: {e}");
                        }
                        reader.close();
                    }
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                    }
                }
                alive2.store(false, Ordering::Relaxed);
                let _ = finished_tx.send(());
            })
            .map_err(|e| format!("no se pudo crear el hilo de la cámara: {e}"))?;
        match opened_rx.recv() {
            Ok(Ok(())) => Ok(Self { alive, stop, finished: Some(finished_rx) }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("el hilo de la cámara terminó sin abrirla".into()),
        }
    }

    /// `false` si la cámara se desconectó o falló.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for CameraStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Si la lectura sigue bloqueada (cámara colgada), el hilo termina solo al volver.
        if let Some(finished) = self.finished.take() {
            let _ = finished.recv_timeout(STOP_TIMEOUT);
        }
    }
}

/// Un formato nativo de la cámara.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mode {
    width: u32,
    height: u32,
    fps: f64,
    /// Coste de conversión del subtipo: 0 NV12, 1 YUY2, 2 MJPG, 3 otros.
    cost: u8,
}

/// Los fps del lienzo (o, si la cámara no los da,
/// los más altos por debajo) y, con ellos, el formato más pequeño que llegue al
/// alto del lienzo (o el más grande si ninguno llega). `None`: el formato por defecto.
fn choose_mode(modes: &[Mode], options: Options) -> Option<usize> {
    let wanted = f64::from(options.fps.max(1));
    let offers = |m: &Mode, fps: f64| (m.fps - fps).abs() < FPS_TOLERANCE;
    let fps = if modes.iter().any(|m| offers(m, wanted)) {
        wanted
    } else {
        let below = modes.iter().map(|m| m.fps).filter(|&f| f < wanted && f >= 1.0).fold(0.0, f64::max);
        if below <= 0.0 {
            return None;
        }
        below
    };
    let reaches = |m: &Mode| m.height >= options.canvas_height;
    modes
        .iter()
        .enumerate()
        .filter(|(_, m)| offers(m, fps))
        .min_by(|(_, a), (_, b)| {
            let size = match (reaches(a), reaches(b)) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                (true, true) => a.height.cmp(&b.height),
                (false, false) => b.height.cmp(&a.height),
            };
            size.then(a.cost.cmp(&b.cost))
        })
        .map(|(index, _)| index)
}

/// Lector abierto, en NV12.
struct Reader {
    reader: IMFSourceReader,
    source: IMFMediaSource,
    pool: Option<BufferPool>,
    width: u32,
    height: u32,
    stride: u32,
    matrix: ColorMatrix,
}

impl Reader {
    fn open(id: &str, options: Options) -> Result<Self, String> {
        let device = devices()
            .into_iter()
            .find(|d| string_attribute(d, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).as_deref() == Some(id))
            .ok_or_else(|| "la cámara no está conectada".to_string())?;
        let name = string_attribute(&device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_default();
        // SAFETY: llamadas COM sobre objetos de este hilo; los atributos viven toda la llamada.
        let (source, reader) = unsafe {
            let source: IMFMediaSource = device.ActivateObject().map_err(|e| format!("{name}: {e}"))?;
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1).map_err(|e| e.to_string())?;
            let attributes = attributes.ok_or("sin atributos")?;
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1).map_err(|e| e.to_string())?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, &attributes);
            match reader {
                Ok(reader) => (source, reader),
                Err(e) => {
                    let _ = source.Shutdown();
                    return Err(format!("{name}: {e}"));
                }
            }
        };
        let mut this =
            Self { reader, source, pool: None, width: 0, height: 0, stride: 0, matrix: ColorMatrix::Bt601 };
        if let Err(e) = this.configure(&name, options) {
            this.close();
            return Err(e);
        }
        Ok(this)
    }

    fn configure(&mut self, name: &str, options: Options) -> Result<(), String> {
        let natives = self.native_types();
        let modes: Vec<Mode> = natives.iter().filter_map(mode_of).collect();
        // `mode_of` sólo descarta tipos sin tamaño: se alinean por filtro igual.
        let typed: Vec<&IMFMediaType> = natives.iter().filter(|t| mode_of(t).is_some()).collect();
        if let Some(index) = choose_mode(&modes, options) {
            self.select_native(typed[index], modes[index]);
            log::info!("{name}: {}×{} a {:.0} fps (lienzo a {})", modes[index].width, modes[index].height, modes[index].fps, options.fps);
        } else {
            log::info!("{name}: no da {} fps; se usa su formato por defecto", options.fps);
        }
        // SAFETY: tipo recién creado; llamadas COM sobre el lector de este hilo.
        unsafe {
            let output = MFCreateMediaType().map_err(|e| e.to_string())?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| e.to_string())?;
            self.reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).map_err(|e| e.to_string())?;
            self.reader.SetStreamSelection(STREAM, true).map_err(|e| e.to_string())?;
            self.reader
                .SetCurrentMediaType(STREAM, None, &output)
                .map_err(|e| format!("{name}: no entrega NV12: {e}"))?;
        }
        self.refresh_format()
    }

    fn native_types(&self) -> Vec<IMFMediaType> {
        // SAFETY: lector de este hilo; termina con `MF_E_NO_MORE_TYPES`.
        (0..).map_while(|i| unsafe { self.reader.GetNativeMediaType(STREAM, i) }.ok()).collect()
    }

    /// Fija el formato nativo elegido (ya va a los fps del lienzo o a los más
    /// altos por debajo).
    fn select_native(&self, native: &IMFMediaType, mode: Mode) {
        // SAFETY: tipo COM de este hilo, ofrecido por la propia cámara.
        if let Err(e) = unsafe { self.reader.SetCurrentMediaType(STREAM, None, native) } {
            log::warn!("La cámara rechazó su propio formato {}×{}: {e}", mode.width, mode.height);
        }
    }

    /// Lee tamaño, paso y matriz del tipo NV12 que entrega el lector.
    fn refresh_format(&mut self) -> Result<(), String> {
        // SAFETY: lector de este hilo.
        let current = unsafe { self.reader.GetCurrentMediaType(STREAM) }.map_err(|e| e.to_string())?;
        let (width, height) = frame_size(&current).ok_or("formato sin tamaño")?;
        // SAFETY: lectura de atributos del tipo.
        let (stride, matrix) = unsafe {
            let stride = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs()).unwrap_or(width);
            let matrix = match current.GetUINT32(&MF_MT_YUV_MATRIX) {
                Ok(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => ColorMatrix::Bt601,
                Ok(_) => ColorMatrix::Bt709,
                // Sin etiqueta: SD es BT.601 y HD BT.709 (lo habitual en webcams).
                Err(_) if height < 720 => ColorMatrix::Bt601,
                Err(_) => ColorMatrix::Bt709,
            };
            (stride.max(width), matrix)
        };
        if width % 2 != 0 || height % 2 != 0 {
            return Err(format!("tamaño NV12 impar: {width}×{height}"));
        }
        let pool = BufferPool::new(width, height, format::NV12_VIDEO_RANGE, matrix).ok_or("sin buffers")?;
        (self.width, self.height, self.stride, self.matrix, self.pool) = (width, height, stride, matrix, Some(pool));
        Ok(())
    }

    fn run(&mut self, stop: &AtomicBool, mut on_frame: impl FnMut(PixelBuffer)) -> Result<(), String> {
        while !stop.load(Ordering::Relaxed) {
            let mut flags = 0u32;
            let mut sample = None;
            // SAFETY: lectura síncrona del lector de este hilo; las salidas son locales.
            unsafe { self.reader.ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample)) }
                .map_err(|e| e.to_string())?;
            let flags = MF_SOURCE_READER_FLAG(flags as i32);
            if flags.0 & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0 {
                return Err("la cámara se desconectó".into());
            }
            if flags.0 & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
                self.refresh_format()?;
            }
            if let Some(frame) = sample.and_then(|s| self.frame(&s)) {
                on_frame(frame);
            }
        }
        Ok(())
    }

    /// Copia una muestra NV12 a un buffer propio. `None` si no encaja.
    fn frame(&self, sample: &IMFSample) -> Option<PixelBuffer> {
        let mut out = self.pool.as_ref()?.next_mut()?;
        // SAFETY: el búfer se lee sólo entre `Lock` y `Unlock`, con la longitud que devuelve.
        let copied = unsafe {
            let buffer = sample.ConvertToContiguousBuffer().ok()?;
            let mut data = std::ptr::null_mut();
            let mut len = 0;
            buffer.Lock(&mut data, None, Some(&mut len)).ok()?;
            let copied = !data.is_null()
                && copy_nv12(std::slice::from_raw_parts(data, len as usize), self.stride as usize, &mut out);
            let _ = buffer.Unlock();
            copied
        };
        copied.then(|| out.into_shared())
    }

    fn close(&self) {
        // SAFETY: apagado de la fuente propia; libera la cámara (y su piloto).
        let _ = unsafe { self.source.Shutdown() };
    }
}

/// Copia NV12 contiguo (planos Y y UV con paso `stride`) al buffer `out`.
fn copy_nv12(src: &[u8], stride: usize, out: &mut PixelBufferMut) -> bool {
    let (width, height) = (out.width(), out.height());
    if stride < width || src.len() < stride * height * 3 / 2 {
        return false;
    }
    let Some(mut lock) = out.lock() else { return false };
    for (index, offset, rows) in [(0, 0, height), (1, stride * height, height / 2)] {
        let Some(plane) = lock.plane_mut(index) else { return false };
        for row in 0..rows {
            let from = &src[offset + row * stride..][..width];
            plane.data[row * plane.stride..][..width].copy_from_slice(from);
        }
    }
    true
}

fn devices() -> Vec<IMFActivate> {
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `MFEnumDeviceSources` reserva `list` con `count` elementos; se
    // toman todos (el arreglo queda con `None`) y se libera con `CoTaskMemFree`.
    unsafe {
        let mut attributes = None;
        if MFCreateAttributes(&mut attributes, 1).is_err() {
            return Vec::new();
        }
        let Some(attributes) = attributes else { return Vec::new() };
        if attributes.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID).is_err()
            || MFEnumDeviceSources(&attributes, &mut list, &mut count).is_err()
            || list.is_null()
        {
            return Vec::new();
        }
        let found = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
        CoTaskMemFree(Some(list as *const _));
        found
    }
}

fn string_attribute(attributes: &impl Interface, key: &GUID) -> Option<String> {
    let attributes: IMFAttributes = attributes.cast().ok()?;
    let mut text = PWSTR::null();
    let mut len = 0;
    // SAFETY: `GetAllocatedString` reserva `text`, que se copia y se libera con `CoTaskMemFree`.
    unsafe {
        attributes.GetAllocatedString(key, &mut text, &mut len).ok()?;
        if text.is_null() {
            return None;
        }
        let value = text.to_string().ok();
        CoTaskMemFree(Some(text.0 as *const _));
        value
    }
}

/// Ancho y alto empaquetados en `MF_MT_FRAME_SIZE`.
fn frame_size(media_type: &IMFMediaType) -> Option<(u32, u32)> {
    // SAFETY: lectura de un atributo del tipo.
    let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let (width, height) = ((packed >> 32) as u32, packed as u32);
    (width > 0 && height > 0).then_some((width, height))
}

fn mode_of(media_type: &IMFMediaType) -> Option<Mode> {
    let (width, height) = frame_size(media_type)?;
    // SAFETY: lectura de atributos del tipo.
    let (rate, subtype) = unsafe { (media_type.GetUINT64(&MF_MT_FRAME_RATE).ok(), media_type.GetGUID(&MF_MT_SUBTYPE).ok()) };
    let fps = rate
        .map(|packed| ((packed >> 32) as u32, packed as u32))
        .filter(|&(_, den)| den > 0)
        .map_or(0.0, |(num, den)| f64::from(num) / f64::from(den));
    let cost = match subtype {
        Some(s) if s == MFVideoFormat_NV12 => 0,
        Some(s) if s == MFVideoFormat_YUY2 => 1,
        Some(s) if s == MFVideoFormat_MJPG => 2,
        _ => 3,
    };
    Some(Mode { width, height, fps, cost })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(height: u32, fps: f64, cost: u8) -> Mode {
        Mode { width: height * 16 / 9, height, fps, cost }
    }

    #[test]
    fn picks_the_smallest_mode_reaching_the_canvas_at_its_fps() {
        let modes = [mode(480, 30.0, 1), mode(1080, 30.0, 2), mode(720, 30.0, 2), mode(720, 60.0, 2), mode(720, 30.0, 0)];
        let pick = |height, fps| choose_mode(&modes, Options { canvas_height: height, fps });
        // 720p a 30: el NV12 (sin conversión) antes que el MJPG del mismo tamaño.
        assert_eq!(pick(720, 30), Some(4));
        assert_eq!(pick(1080, 30), Some(1));
        // Ninguno llega a 1440: el más grande.
        assert_eq!(pick(1440, 30), Some(1));
        assert_eq!(pick(720, 60), Some(3));
    }

    #[test]
    fn falls_back_to_the_highest_rate_below_the_canvas() {
        let modes = [mode(720, 15.0, 0), mode(1080, 30.0, 2), mode(480, 29.97, 1)];
        // A 60 fps no hay nada: los más altos por debajo (30 y 29,97 cuentan igual).
        assert_eq!(choose_mode(&modes, Options { canvas_height: 1080, fps: 60 }), Some(1));
        assert_eq!(choose_mode(&modes, Options { canvas_height: 480, fps: 60 }), Some(2));
        assert_eq!(choose_mode(&[mode(720, 0.0, 0)], Options { canvas_height: 720, fps: 30 }), None);
    }

    #[test]
    fn copies_nv12_planes_with_a_wider_stride() {
        let (width, height, stride) = (4usize, 2usize, 6usize);
        let mut src = vec![0u8; stride * height * 3 / 2];
        src[..width].copy_from_slice(&[1, 2, 3, 4]);
        src[stride..stride + width].copy_from_slice(&[5, 6, 7, 8]);
        src[stride * height..stride * height + width].copy_from_slice(&[9, 10, 11, 12]);
        let pool = BufferPool::new(width as u32, height as u32, format::NV12_VIDEO_RANGE, ColorMatrix::Bt601).unwrap();
        let mut out = pool.next_mut().unwrap();
        assert!(copy_nv12(&src, stride, &mut out));
        let frame = out.into_shared();
        let lock = frame.lock_read().unwrap();
        assert_eq!(lock.plane(0).unwrap().row(1, width), &[5, 6, 7, 8]);
        assert_eq!(lock.plane(1).unwrap().row(0, width), &[9, 10, 11, 12]);
        let mut short = pool.next_mut().unwrap();
        assert!(!copy_nv12(&src[..10], stride, &mut short));
    }

    #[test]
    fn connected_cameras_deliver_nv12_frames() {
        assert!(CameraStream::start("no-existe", Options { canvas_height: 720, fps: 30 }, |_| {}).is_err());
        let cameras = cameras();
        eprintln!("cámaras: {cameras:?}");
        let Some(camera) = cameras.first() else { return eprintln!("sin cámara: se omite") };
        let (tx, rx) = mpsc::channel();
        let stream = CameraStream::start(&camera.id, Options { canvas_height: 720, fps: 30 }, move |frame| {
            let _ = tx.send(frame);
        });
        let stream = match stream {
            Ok(stream) => stream,
            // Otra app puede tenerla en uso o la privacidad de Windows puede bloquearla.
            Err(e) => return eprintln!("no se pudo abrir {}: {e}", camera.name),
        };
        let frame = rx.recv_timeout(Duration::from_secs(5)).expect("sin frames de la cámara");
        assert_eq!(frame.pixel_format(), format::NV12_VIDEO_RANGE);
        assert!(frame.width() > 0 && frame.height() > 0);
        assert!(stream.is_alive());
        drop(stream);
    }
}
