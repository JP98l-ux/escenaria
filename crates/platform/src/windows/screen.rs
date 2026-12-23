//! Captura de pantallas y ventanas con Windows.Graphics.Capture (Windows 10
//! 1903 o posterior), más la lista de ventanas que se pueden capturar.
//!
//! Los frames llegan como texturas D3D11 BGRA y se copian, dentro de la GPU, a
//! una textura compartida que el compositor abre sin pasar por la CPU (a
//! 1080p60 eran ~500 MB/s de ida y vuelta). Con `ESCENARIA_SCREEN_CPU` en el
//! entorno, o si la GPU no deja compartir, se copian a la CPU como antes.

use super::cg;
use super::com::{Com, Mta};
use super::cv::{BufferPool, ColorMatrix, PixelBuffer, SharedSurface, format};
use super::from_wide;

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW, GetMonitorInfoW, MONITORINFO};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOTOWNER, GWL_EXSTYLE, GetAncestor, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, HSTRING, IInspectable, Interface, PWSTR};

/// Ventanas más pequeñas no se ofrecen (tooltips, barras sueltas…).
const MIN_WINDOW: (i32, i32) = (120, 80);
/// Frames que retiene WGC: con dos, uno se copia mientras llega el siguiente.
const POOL_FRAMES: i32 = 2;
/// Lo mínimo entre frames de WGC: menos que el refresco de cualquier pantalla.
const MIN_UPDATE_INTERVAL: Duration = Duration::from_millis(1);
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
/// Cuánto antes de su hora se acepta un frame (fracción del intervalo del
/// lienzo), para no perderlo por la variación con que llegan.
const PACING_SLACK: f64 = 0.25;
/// Tope de texturas compartidas por captura (se crean según hacen falta). El
/// compositor retiene las de uno o dos ticks hasta que la GPU las lee y, en una
/// pantalla de 120 Hz o más, llegan varios frames por tick. Medido jugando: 3
/// ocupadas a veces; el resto es margen. Sólo se reescribe una que nadie más retiene.
const SHARED_FRAMES: usize = 8;
/// Intervalo entre frames de una captura en espera (abierta sin verse).
const STANDBY_UPDATE_INTERVAL: Duration = Duration::from_millis(200);
/// Cada cuánto se comprueba que la GPU sigue ahí: si se pierde, WGC deja de
/// mandar frames sin avisar.
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Cada cuánto se anota el uso de las texturas (con `ESCENARIA_FRAME_TIMINGS=1`).
const USAGE_LOG_INTERVAL: Duration = Duration::from_secs(1);
/// Cada cuánto se mira en la CPU si la imagen es negra (para el aviso previo a emitir).
const BLACK_PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// Lo más que se espera a que la GPU copie un frame antes de descartarlo.
const GPU_COPY_LIMIT: Duration = Duration::from_millis(50);
/// Rejilla y umbral del aviso de imagen negra (los mismos que `engine::sys::is_black`).
const BLACK_GRID: (usize, usize) = (48, 27);
const BLACK_MAX_LEVEL: u8 = 30;

/// Ventana que se puede capturar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// El `HWND` (los handles de ventana caben en 32 bits).
    pub id: u32,
    pub title: String,
    /// Nombre del ejecutable sin extensión.
    pub app: String,
    pub width: u32,
    pub height: u32,
}

/// Ventanas de primer nivel visibles, con título y de otros procesos.
pub fn windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` es el `&mut Vec<HWND>` que pasa `windows`, vivo durante la enumeración.
        let handles = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        handles.push(hwnd);
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: el callback sólo usa `handles`, que sobrevive a la llamada síncrona.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut handles as *mut _ as isize)) };
    let own_pid = std::process::id();
    handles.into_iter().filter_map(|hwnd| window_info(hwnd, own_pid)).collect()
}

/// `(app, título)` de una ventana abierta, aunque esté minimizada; `None` si ya no existe.
pub fn window_identity(id: u32) -> Option<(String, String)> {
    let hwnd = HWND(id as usize as *mut _);
    let mut pid = 0u32;
    // SAFETY: salida local; con un handle que ya no existe devuelve 0.
    if unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) } == 0 {
        return None;
    }
    Some((process_name(pid).unwrap_or_default(), window_title(hwnd)))
}

fn window_title(hwnd: HWND) -> String {
    let mut title = [0u16; 512];
    // SAFETY: búfer local; si la ventana se cerró, devuelve 0.
    let len = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
    String::from_utf16_lossy(&title[..len])
}

fn window_info(hwnd: HWND, own_pid: u32) -> Option<WindowInfo> {
    // SAFETY: `hwnd` viene de `EnumWindows`; si se cerró, las llamadas fallan sin más.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd {
            return None;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 || is_cloaked(hwnd) {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).ok()?;
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if width < MIN_WINDOW.0 || height < MIN_WINDOW.1 {
            return None;
        }
        let title = window_title(hwnd);
        if title.trim().is_empty() {
            return None;
        }
        Some(WindowInfo {
            id: hwnd.0 as usize as u32,
            title,
            app: process_name(pid).unwrap_or_default(),
            width: width as u32,
            height: height as u32,
        })
    }
}

/// Ventanas «ocultas» por DWM (apps UWP suspendidas, otros escritorios virtuales).
fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: salida local del tamaño que se indica.
    let ok = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), size_of::<u32>() as u32)
    };
    ok.is_ok() && cloaked != 0
}

fn process_name(pid: u32) -> Option<String> {
    // SAFETY: acceso de sólo consulta; el handle se cierra antes de salir.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(process);
        let path = String::from_utf16_lossy(&path[..len as usize]);
        let file = std::path::Path::new(&path).file_stem()?.to_string_lossy().to_string();
        ok.then_some(file)
    }
}

/// Pantalla principal (la de la barra de tareas).
pub fn primary_display() -> Option<u32> {
    cg::monitors().into_iter().find(|monitor| {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        // SAFETY: `info` con `cbSize` puesto, como pide la API.
        unsafe { GetMonitorInfoW(monitor.handle, &mut info) }.as_bool() && info.dwFlags & MONITORINFOF_PRIMARY != 0
    })
    .map(|monitor| monitor.id)
}

/// Nombre del monitor conectado a una pantalla («Generic PnP Monitor», «DELL U2720Q»…).
pub fn display_name(id: u32) -> Option<String> {
    let adapter = HSTRING::from(cg::display_uuid(id));
    let mut device = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    // SAFETY: nombre terminado en NUL y estructura local con `cb` puesto.
    if !unsafe { EnumDisplayDevicesW(&adapter, 0, &mut device, 0) }.as_bool() {
        return None;
    }
    Some(from_wide(&device.DeviceString)).filter(|name| !name.is_empty())
}

/// Qué se captura.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Pantalla por su identificador (ver `cg`).
    Display(u32),
    /// Ventana por su `HWND`.
    Window(u32),
}

/// Opciones de una captura.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Dibujar el puntero.
    pub cursor: bool,
    /// Como mucho estos frames por segundo (los del lienzo).
    pub max_fps: u32,
}

/// Captura en marcha; se para al soltarla.
pub struct ScreenStream {
    alive: Arc<AtomicBool>,
    /// Pone la captura en espera o la despierta; al soltarlo, se para.
    control: Option<mpsc::Sender<bool>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenStream {
    /// Empieza a capturar `target` y entrega cada frame (BGRA) a `on_frame`
    /// desde un hilo de WGC.
    pub fn start(target: Target, options: Options, on_frame: impl FnMut(PixelBuffer) + Send + 'static) -> Result<Self, String> {
        let alive = Arc::new(AtomicBool::new(true));
        let (opened_tx, opened_rx) = mpsc::channel();
        let (control_tx, control_rx) = mpsc::channel::<bool>();
        let alive2 = alive.clone();
        // Los objetos de WinRT se crean y se cierran en un hilo con COM propio.
        let thread = std::thread::Builder::new()
            .name("escenaria-wgc".into())
            .spawn(move || {
                keep_mta_alive();
                let _com = Com::init();
                match Session::open(target, options, alive2, on_frame) {
                    Ok(session) => {
                        let _ = opened_tx.send(Ok(()));
                        loop {
                            match control_rx.recv_timeout(DEVICE_CHECK_INTERVAL) {
                                Ok(standby) => session.set_standby(standby),
                                Err(mpsc::RecvTimeoutError::Timeout) => session.check_device(),
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        session.close();
                    }
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| format!("no se pudo crear el hilo de captura: {e}"))?;
        let this = Self { alive, control: Some(control_tx), thread: Some(thread) };
        match opened_rx.recv() {
            Ok(Ok(())) => Ok(this),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("el hilo de captura terminó sin abrirla".into()),
        }
    }

    /// En espera sólo llegan unos pocos frames por segundo: la captura sigue
    /// abierta, con una imagen reciente, casi sin gasto. No bloquea.
    pub fn set_standby(&self, standby: bool) {
        if let Some(control) = &self.control {
            let _ = control.send(standby);
        }
    }

    /// `false` si la captura terminó (ventana cerrada, pantalla desconectada…).
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

/// Mantiene el MTA del proceso para siempre desde la primera captura. Si el
/// último hilo MTA sale (al cerrar una captura sin grabar), COM descarga
/// `GraphicsCapture.dll` mientras sus hilos internos aún terminan, y el
/// proceso cae con un acceso inválido.
fn keep_mta_alive() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| match Mta::acquire() {
        Ok(mta) => std::mem::forget(mta),
        Err(e) => log::warn!("No se pudo fijar el MTA de COM: {e}"),
    });
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        drop(self.control.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Session {
    device: ID3D11Device,
    alive: Arc<AtomicBool>,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// Intervalo mínimo entre frames cuando se ve; `None` si Windows no deja cambiarlo.
    active_interval: Option<TimeSpan>,
}

impl Session {
    fn open(
        target: Target,
        options: Options,
        alive: Arc<AtomicBool>,
        on_frame: impl FnMut(PixelBuffer) + Send + 'static,
    ) -> Result<Self, String> {
        let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err("Windows.Graphics.Capture no está disponible (hace falta Windows 10 1903 o posterior)".into());
        }
        let item = capture_item(target)?;
        let (device, context) = super::d3d11::create_device().map_err(|e| fail("sin dispositivo Direct3D 11", e))?;
        let winrt_device = winrt_device(&device).map_err(|e| fail("sin dispositivo WinRT", e))?;
        let size = item.Size().map_err(|e| fail("tamaño de la captura", e))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, PIXEL_FORMAT, POOL_FRAMES, size)
            .map_err(|e| fail("no se pudo crear el pool de frames", e))?;
        let fence = super::d3d11::GpuFence::new(&device, &context);
        let shared = SharedFrames::new(std::env::var_os("ESCENARIA_SCREEN_CPU").is_none());
        let shares_on_gpu = shared.enabled;
        let reader = Mutex::new(FrameReader {
            device: device.clone(),
            context,
            fence,
            winrt_device,
            size,
            staging: None,
            pool: None,
            shared,
            pacer: FramePacer::new(options.max_fps),
            on_frame,
        });
        let on_arrived = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            if let (Ok(pool), Ok(mut reader)) = (pool.ok(), reader.lock()) {
                reader.read(pool);
            }
            Ok(())
        });
        pool.FrameArrived(&on_arrived).map_err(|e| fail("FrameArrived", e))?;
        let closed = alive.clone();
        let on_closed = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            closed.store(false, Ordering::Relaxed);
            Ok(())
        });
        item.Closed(&on_closed).map_err(|e| fail("Closed", e))?;
        let session = pool.CreateCaptureSession(&item).map_err(|e| fail("no se pudo crear la sesión", e))?;
        let _ = session.SetIsCursorCaptureEnabled(options.cursor);
        // Sin el borde amarillo (Windows 11; en 10 no existe y se ignora).
        let _ = session.SetIsBorderRequired(false);
        // Por defecto Windows 11 entrega como mucho 60 fps, desfasados de los ticks del
        // compositor, y se repite imagen. Con todos los de la pantalla siempre hay uno
        // reciente. La copia a la CPU es cara y se queda con el límite.
        if shares_on_gpu {
            let _ = session.SetMinUpdateInterval(MIN_UPDATE_INTERVAL.into());
        }
        session.StartCapture().map_err(|e| fail("no se pudo empezar a capturar", e))?;
        let active_interval = session.MinUpdateInterval().ok();
        Ok(Self { device, alive, pool, session, active_interval })
    }

    /// Con la GPU perdida la captura se da por terminada: quien la abrió abre otra.
    fn check_device(&self) {
        if super::d3d11::is_lost(&self.device) && self.alive.swap(false, Ordering::Relaxed) {
            log::warn!("La captura perdió la GPU (¿se reinició el driver?): se vuelve a abrir");
        }
    }

    fn set_standby(&self, standby: bool) {
        let Some(active) = self.active_interval else { return };
        let interval = if standby { STANDBY_UPDATE_INTERVAL.into() } else { active };
        if let Err(e) = self.session.SetMinUpdateInterval(interval) {
            log::warn!("No se pudo cambiar el ritmo de la captura: {e}");
        }
    }

    fn close(self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn capture_item(target: Target) -> Result<GraphicsCaptureItem, String> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("sin interop de captura: {e}"))?;
    match target {
        Target::Display(id) => {
            let monitor = cg::monitors().into_iter().find(|m| m.id == id).ok_or("pantalla no conectada")?;
            // SAFETY: `HMONITOR` actual de un monitor conectado.
            unsafe { interop.CreateForMonitor(monitor.handle) }.map_err(|e| format!("pantalla no capturable: {e}"))
        }
        Target::Window(id) => {
            let hwnd = HWND(id as usize as *mut _);
            // SAFETY: si la ventana ya no existe la llamada falla sin más.
            unsafe { interop.CreateForWindow(hwnd) }.map_err(|e| format!("ventana no capturable: {e}"))
        }
    }
}

fn winrt_device(device: &ID3D11Device) -> windows::core::Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: dispositivo DXGI válido.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()
}

/// Entrega cada frame de WGC: en una textura compartida o copiado a la CPU.
struct FrameReader<F> {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Con ella el frame se entrega sin esperar a que la GPU acabe de copiarlo
    /// (el compositor espera en su cola). `None` sin fences: se espera aquí.
    fence: Option<super::d3d11::GpuFence>,
    winrt_device: IDirect3DDevice,
    size: SizeInt32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pool: Option<BufferPool>,
    shared: SharedFrames,
    /// En la vía CPU, qué frames se quedan (el resto se descarta antes de copiarlo).
    pacer: FramePacer,
    on_frame: F,
}

/// Reparte los frames de la captura al ritmo del lienzo cuando se copian a la
/// CPU (cada copia es cara).
///
/// Antes se exigía un intervalo mínimo desde el último frame, y con un juego
/// entre 60 y 120 fps eso deja la mitad: a 100 fps llegan cada 10 ms y sólo
/// pasaba uno de cada dos (50 fps grabados). Aquí cada frame tiene su hora en
/// pasos exactos del intervalo, así que sobre la media sale el ritmo pedido.
struct FramePacer {
    interval: Duration,
    slack: Duration,
    next_due: Option<Instant>,
}

impl FramePacer {
    fn new(max_fps: u32) -> Self {
        let interval = Duration::from_secs_f64(1.0 / f64::from(max_fps.max(1)));
        Self { interval, slack: interval.mul_f64(PACING_SLACK), next_due: None }
    }

    fn is_due(&self, now: Instant) -> bool {
        self.next_due.is_none_or(|due| now + self.slack >= due)
    }

    /// Se entregó un frame en `now`: el siguiente toca un intervalo después
    /// de la hora de éste. Si la captura estuvo parada (pantalla quieta), se
    /// vuelve a contar desde ahora en vez de soltar frames de golpe.
    fn taken(&mut self, now: Instant) {
        let next = self.next_due.map_or(now, |due| due) + self.interval;
        self.next_due = Some(if next <= now { now + self.interval } else { next });
    }
}

// SAFETY: el dispositivo D3D11 es multihilo por defecto (sin
// D3D11_CREATE_DEVICE_SINGLETHREADED) y el contexto inmediato sólo se usa
// dentro del `Mutex` que envuelve al lector, nunca a la vez desde dos hilos.
unsafe impl<F: Send> Send for FrameReader<F> {}

impl<F: FnMut(PixelBuffer)> FrameReader<F> {
    fn read(&mut self, pool: &Direct3D11CaptureFramePool) {
        let Ok(frame) = pool.TryGetNextFrame() else { return };
        // En la GPU copiar un frame cuesta microsegundos: se entregan todos y el
        // compositor toma el más reciente en cada tick (como OBS). Con un ritmo
        // propio, desfasado de los ticks, a veces caen dos frames en un tick y
        // ninguno en el siguiente, y se repite imagen (≈ 4–7 por segundo jugando).
        if !self.shared.enabled && !self.pacer.is_due(Instant::now()) {
            let _ = frame.Close();
            return;
        }
        // La ventana cambió de tamaño: el pool se rehace y se descarta este frame.
        if let Ok(size) = frame.ContentSize()
            && (size.Width != self.size.Width || size.Height != self.size.Height)
            && size.Width > 0
            && size.Height > 0
        {
            self.size = size;
            let _ = pool.Recreate(&self.winrt_device, PIXEL_FORMAT, POOL_FRAMES, size);
            return;
        }
        let texture = frame
            .Surface()
            .and_then(|surface| surface.cast::<IDirect3DDxgiInterfaceAccess>())
            // SAFETY: superficie de WGC respaldada por una textura D3D11.
            .and_then(|access| unsafe { access.GetInterface::<ID3D11Texture2D>() });
        match texture {
            Ok(texture) => {
                let buffer = if self.shared.enabled { self.share(&texture) } else { self.copy_to_cpu(&texture) };
                // La copia ya está encolada: el buffer vuelve al pool de WGC sin
                // esperar a la GPU (retenerlo le deja sin sitio para frames nuevos).
                let _ = frame.Close();
                if let Some(buffer) = buffer {
                    self.pacer.taken(Instant::now());
                    (self.on_frame)(buffer);
                }
            }
            Err(e) => {
                log::debug!("Frame de captura sin textura: {e}");
                let _ = frame.Close();
            }
        }
    }

    /// Copia el frame, dentro de la GPU, a una textura compartida libre y la
    /// entrega sin esperar a que la copia termine (el frame lleva el punto de
    /// la fence en que estará lista). `None` (el frame se pierde) si no hay
    /// ninguna libre; si no se pueden crear, pasa a copiar a la CPU.
    fn share(&mut self, texture: &ID3D11Texture2D) -> Option<PixelBuffer> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: textura válida; salida local.
        unsafe { texture.GetDesc(&mut desc) };
        let Some((target, surface)) = self.shared.free_slot(&self.device, desc.Width, desc.Height) else {
            if !self.shared.enabled {
                log::warn!("La GPU no deja compartir la captura de pantalla: se copia a la CPU");
            }
            return None;
        };
        // SAFETY: misma forma y formato (BGRA de WGC); el contexto sólo se usa desde este lector.
        unsafe { self.context.CopyResource(&target, texture) };
        if self.shared.probe_due() {
            self.shared.black = self.probe_black(texture, &desc);
        }
        let ready = self.fence.as_mut().and_then(super::d3d11::GpuFence::signal);
        if ready.is_none() && !super::d3d11::wait_idle(&self.device, &self.context, GPU_COPY_LIMIT) {
            return None;
        }
        let frame = PixelBuffer::from_gpu(surface, desc.Width as usize, desc.Height as usize, self.shared.black)?;
        match ready {
            Some(ready) => frame.with_gpu_ready(ready),
            None => Some(frame),
        }
    }

    /// ¿El frame es negro? Lo lee a la CPU (caro: sólo de vez en cuando).
    fn probe_black(&mut self, texture: &ID3D11Texture2D, desc: &D3D11_TEXTURE2D_DESC) -> Option<bool> {
        let staging = self.staging_for(desc)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: misma forma y formato; textura de lectura de CPU que se
        // desmapea antes de salir; se lee dentro de `RowPitch × Height`.
        unsafe {
            self.context.CopyResource(&staging, texture);
            self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
            let pitch = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * desc.Height as usize);
            let black = bgra_is_black(data, pitch, desc.Width as usize, desc.Height as usize);
            self.context.Unmap(&staging, 0);
            Some(black)
        }
    }

    fn copy_to_cpu(&mut self, texture: &ID3D11Texture2D) -> Option<PixelBuffer> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: textura válida; salida local.
        unsafe { texture.GetDesc(&mut desc) };
        let staging = self.staging_for(&desc)?;
        let pool = self.pool.as_ref()?;
        // SAFETY: mismas dimensiones y formato (ver `staging_for`); el contexto
        // sólo se usa desde este lector.
        unsafe { self.context.CopyResource(&staging, texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: textura de lectura de CPU; se desmapea antes de salir.
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.ok()?;
        let mut out = pool.next_mut();
        if let Some(out) = out.as_mut()
            && let Some(mut lock) = out.lock()
            && let Some(plane) = lock.plane_mut(0)
        {
            let row = (desc.Width as usize * 4).min(plane.stride);
            for y in 0..(desc.Height as usize).min(plane.height) {
                // SAFETY: `Map` garantiza `RowPitch` bytes por fila durante `Height` filas.
                let src = unsafe {
                    std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row)
                };
                plane.data[y * plane.stride..y * plane.stride + row].copy_from_slice(src);
            }
        }
        // SAFETY: empareja el `Map` anterior.
        unsafe { self.context.Unmap(&staging, 0) };
        out.map(|buffer| buffer.into_shared())
    }

    /// Textura de lectura y pool de buffers del tamaño del frame.
    fn staging_for(&mut self, desc: &D3D11_TEXTURE2D_DESC) -> Option<ID3D11Texture2D> {
        if let Some((texture, w, h)) = &self.staging
            && (*w, *h) == (desc.Width, desc.Height)
        {
            return Some(texture.clone());
        }
        let staging_desc = D3D11_TEXTURE2D_DESC {
            MipLevels: 1,
            ArraySize: 1,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..*desc
        };
        let mut texture = None;
        // SAFETY: descripción válida derivada de la textura de origen; salida local.
        unsafe { self.device.CreateTexture2D(&staging_desc, None, Some(&mut texture)) }.ok()?;
        let texture = texture?;
        self.pool = BufferPool::new(desc.Width, desc.Height, format::BGRA, ColorMatrix::Bt709);
        self.staging = Some((texture.clone(), desc.Width, desc.Height));
        Some(texture)
    }
}

/// Cuántas texturas siguen retenidas al llegar cada frame, para el registro.
struct SlotUsage {
    since: Instant,
    /// `frames[n]`: frames que llegaron con `n` texturas ocupadas.
    frames: [u32; SHARED_FRAMES + 1],
}

impl SlotUsage {
    fn new() -> Self {
        Self { since: Instant::now(), frames: [0; SHARED_FRAMES + 1] }
    }

    fn record(&mut self, busy: usize) {
        self.frames[busy.min(SHARED_FRAMES)] += 1;
        if self.since.elapsed() >= USAGE_LOG_INTERVAL {
            log::info!("captura: frames según texturas ocupadas (0..={SHARED_FRAMES}) {:?}", self.frames);
            *self = Self::new();
        }
    }
}

/// Texturas compartidas de una captura, del tamaño de sus frames.
struct SharedFrames {
    /// `false`: se copia a la CPU (por entorno o porque la GPU no dejó compartir).
    enabled: bool,
    size: (u32, u32),
    slots: Vec<(ID3D11Texture2D, Arc<SharedSurface>)>,
    /// Lo último que se vio en `probe_black`, y cuándo.
    black: Option<bool>,
    probed: Option<Instant>,
    /// Uso de las texturas, sólo en modo diagnóstico.
    usage: Option<SlotUsage>,
}

impl SharedFrames {
    fn new(enabled: bool) -> Self {
        let usage = std::env::var_os("ESCENARIA_FRAME_TIMINGS").is_some_and(|v| v == "1").then(SlotUsage::new);
        Self { enabled, size: (0, 0), slots: Vec::new(), black: None, probed: None, usage }
    }

    /// Una textura que nadie más retiene (el compositor ya soltó su frame), creándola si hace falta.
    fn free_slot(&mut self, device: &ID3D11Device, width: u32, height: u32) -> Option<(ID3D11Texture2D, Arc<SharedSurface>)> {
        if self.size != (width, height) {
            self.slots.clear();
            self.size = (width, height);
        }
        if let Some(usage) = &mut self.usage {
            usage.record(self.slots.iter().filter(|(_, surface)| Arc::strong_count(surface) > 1).count());
        }
        if let Some((texture, surface)) = self.slots.iter().find(|(_, surface)| Arc::strong_count(surface) == 1) {
            return Some((texture.clone(), surface.clone()));
        }
        if self.slots.len() >= SHARED_FRAMES {
            return None;
        }
        let Some((texture, surface)) = super::d3d11::shared_texture(device, width, height) else {
            self.enabled = false;
            return None;
        };
        let surface = Arc::new(surface);
        self.slots.push((texture.clone(), surface.clone()));
        Some((texture, surface))
    }

    fn probe_due(&mut self) -> bool {
        let due = self.probed.is_none_or(|at| at.elapsed() >= BLACK_PROBE_INTERVAL);
        if due {
            self.probed = Some(Instant::now());
        }
        due
    }
}

/// ¿Imagen BGRA negra (o casi)? Muestrea la misma rejilla que `engine::sys::is_black`.
fn bgra_is_black(data: &[u8], stride: usize, width: usize, height: usize) -> bool {
    let (columns, rows) = BLACK_GRID;
    if width == 0 || height == 0 {
        return false;
    }
    (0..rows).all(|gy| {
        let y = (gy * 2 + 1) * height / (rows * 2);
        (0..columns).all(|gx| {
            let at = y * stride + (gx * 2 + 1) * width / (columns * 2) * 4;
            data.get(at..at + 3).is_some_and(|px| px[0].max(px[1]).max(px[2]) <= BLACK_MAX_LEVEL)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames que deja pasar en un segundo una fuente a `source_fps` (con
    /// `jitter_ms` de variación, alternando adelanto y retraso) hacia un
    /// lienzo a `canvas_fps`.
    fn paced(source_fps: f64, canvas_fps: u32, jitter_ms: f64) -> usize {
        let start = Instant::now() + Duration::from_millis(10);
        let mut pacer = FramePacer::new(canvas_fps);
        (0..source_fps as usize)
            .map(|i| {
                let at = start + Duration::from_secs_f64(i as f64 / source_fps);
                let jitter = Duration::from_secs_f64(jitter_ms / 1000.0);
                if i % 2 == 0 { at + jitter } else { at - jitter }
            })
            .filter(|&at| {
                let due = pacer.is_due(at);
                if due {
                    pacer.taken(at);
                }
                due
            })
            .count()
    }

    #[test]
    fn pacing_keeps_the_canvas_rate_with_games_between_60_and_144_fps() {
        for source in [90.0, 100.0, 120.0, 144.0] {
            let frames = paced(source, 60, 0.0);
            assert!((59..=60).contains(&frames), "{source} fps -> {frames}");
        }
        assert!((59..=60).contains(&paced(60.0, 60, 1.0)), "60 Hz con variación");
        assert_eq!(paced(45.0, 60, 0.0), 45, "una fuente lenta pasa entera");
        assert!((29..=30).contains(&paced(60.0, 30, 1.0)), "lienzo a 30 sobre 60 Hz");
    }

    #[test]
    fn pacing_does_not_burst_after_a_still_screen() {
        let start = Instant::now();
        let mut pacer = FramePacer::new(60);
        pacer.taken(start);
        let resumed = start + Duration::from_secs(2);
        assert!(pacer.is_due(resumed));
        pacer.taken(resumed);
        assert!(!pacer.is_due(resumed + Duration::from_millis(5)), "no suelta otro enseguida");
        assert!(pacer.is_due(resumed + Duration::from_millis(17)));
    }

    #[test]
    fn black_probe_needs_every_sampled_pixel_dark() {
        let (w, h, stride) = (96, 54, 96 * 4 + 16);
        let mut data = vec![12u8; stride * h];
        assert!(bgra_is_black(&data, stride, w, h));
        // Un punto de la rejilla con un canal claro basta para no ser negra.
        let at = (h / 54) * stride + (w / 96) * 4;
        data[at + 2] = 200;
        assert!(!bgra_is_black(&data, stride, w, h));
        assert!(!bgra_is_black(&data[..10], stride, w, h), "datos cortos: no se afirma que sea negra");
        assert!(!bgra_is_black(&[], 0, 0, 0));
    }

    #[test]
    fn shared_frames_reuse_only_released_textures() {
        let (device, _context) = super::super::d3d11::create_device().expect("dispositivo");
        let mut frames = SharedFrames::new(true);
        let mut held: Vec<_> = (0..SHARED_FRAMES).map(|_| frames.free_slot(&device, 64, 32).expect("textura").1).collect();
        assert!(frames.free_slot(&device, 64, 32).is_none(), "todas retenidas");
        let reused = held[1].id();
        drop(held.remove(1));
        assert_eq!(frames.free_slot(&device, 64, 32).map(|(_, s)| s.id()), Some(reused), "la que se soltó");
        drop(held);
        // Otro tamaño: texturas nuevas.
        let resized = frames.free_slot(&device, 32, 32).expect("textura").1;
        assert_eq!(frames.slots.len(), 1);
        assert!(frames.enabled);
        drop(resized);
        assert!(frames.probe_due() && !frames.probe_due());
    }


    #[test]
    fn lists_capturable_windows() {
        for window in windows() {
            assert!(!window.title.trim().is_empty());
            assert!(window.width >= MIN_WINDOW.0 as u32 && window.height >= MIN_WINDOW.1 as u32);
        }
        assert!(primary_display().is_some());
        assert_eq!(window_identity(0), None);
    }

    #[test]
    fn captures_the_primary_display() {
        let id = primary_display().expect("pantalla principal");
        let (tx, rx) = mpsc::channel();
        let stream = ScreenStream::start(Target::Display(id), Options { cursor: true, max_fps: 30 }, move |frame| {
            let _ = tx.send((frame.width(), frame.height()));
        })
        .expect("captura");
        let (w, h) = rx.recv_timeout(Duration::from_secs(5)).expect("un frame");
        let (pw, ph) = cg::display_pixels(id).expect("resolución");
        assert_eq!((w as u32, h as u32), (pw, ph));
        assert!(stream.is_alive());
    }

    /// Diagnóstico manual: el ritmo baja en espera y vuelve enseguida al despertar.
    #[test]
    #[ignore = "necesita vídeo en movimiento en pantalla"]
    fn standby_lowers_the_rate_and_wakes_up_fast() {
        let id = primary_display().expect("pantalla principal");
        let (tx, rx) = mpsc::channel();
        let options = Options { cursor: true, max_fps: 60 };
        let stream = ScreenStream::start(Target::Display(id), options, move |_| _ = tx.send(Instant::now())).expect("captura");
        let settle = Duration::from_millis(500);
        let rate = || {
            std::thread::sleep(settle);
            rx.try_iter().for_each(drop);
            std::thread::sleep(Duration::from_secs(3));
            rx.try_iter().count() as f64 / 3.0
        };
        let active = rate();
        stream.set_standby(true);
        let standby = rate();
        let mut wakes = Vec::new();
        for _ in 0..8 {
            stream.set_standby(true);
            std::thread::sleep(settle + Duration::from_millis(37));
            rx.try_iter().for_each(drop);
            let asked = Instant::now();
            stream.set_standby(false);
            let first = rx.recv_timeout(Duration::from_secs(2)).expect("un frame al despertar");
            wakes.push(first.saturating_duration_since(asked).as_millis());
        }
        let again = rate();
        eprintln!("ESPERA activa {active:.1} en espera {standby:.1} otra vez {again:.1} fps; despertar (ms) {wakes:?}");
        assert!(standby <= 6.0 && again > active * 0.8);
    }

    /// Diagnóstico manual: frames por segundo que entrega WGC de la pantalla
    /// principal, con algo en movimiento a más de 60 fps en ella.
    #[test]
    #[ignore = "necesita vídeo en movimiento en pantalla"]
    fn capture_rate() {
        const SECS: u64 = 5;
        let id = primary_display().expect("pantalla principal");
        let (tx, rx) = mpsc::channel();
        let options = Options { cursor: true, max_fps: 60 };
        let _stream = ScreenStream::start(Target::Display(id), options, move |_| _ = tx.send(())).expect("captura");
        std::thread::sleep(Duration::from_secs(SECS));
        eprintln!("CAPTURA {:.1} fps", rx.try_iter().count() as f64 / SECS as f64);
    }
}
