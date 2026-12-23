//! Página web (WebView2) en una ventana fuera de pantalla, con instantáneas.
//!
//! Cada página vive en su propio hilo STA con bucle de mensajes (WebView2 lo
//! exige y así no toca el hilo de la interfaz). El resto de hilos le mandan
//! órdenes por un canal y la despiertan con un mensaje de hilo.
//!
//! Los frames llegan por el screencast de DevTools (`Page.startScreencast`):
//! Chromium manda un frame cada vez que la página cambia y no sigue hasta que
//! se confirma, así que quien consume marca el ritmo con `next_frame`. Los
//! frames van en PNG (con transparencia) o, si la página es opaca, en JPEG. Una página quieta no manda nada; para el primer frame y para
//! comprobar que sigue viva están las instantáneas (`CapturePreview`), mucho
//! más lentas (~1,5 s de una en una a 1080p). Todo se decodifica a BGRA
//! premultiplicado con WIC.
//!
//! `WebView2Loader.dll` se carga al abrir la primera página y sólo desde la
//! carpeta del ejecutable o System32 (nunca la carpeta actual): si falta, las
//! páginas fallan al abrirse y el resto de la app funciona.

use super::com::Com;
use super::draw::{self, Image};
use super::wide;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_COLOR, COREWEBVIEW2_PERMISSION_STATE_DENY,
    ICoreWebView2, ICoreWebView2_4, ICoreWebView2_18, ICoreWebView2Controller, ICoreWebView2Controller2,
    ICoreWebView2Controller3, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CallDevToolsProtocolMethodCompletedHandler,
    CapturePreviewCompletedHandler, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DevToolsProtocolEventReceivedEventHandler,
    DownloadStartingEventHandler, LaunchingExternalUriSchemeEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler,
};
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Security::Cryptography::{CRYPT_STRING_BASE64, CryptStringToBinaryA};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STREAM_SEEK_SET};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WM_APP, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{HRESULT, Interface, PCWSTR, w};

/// Mensaje de hilo que avisa de que hay órdenes en el canal.
const WM_COMMANDS: u32 = WM_APP + 1;
const WINDOW_CLASS: PCWSTR = w!("EscenariaWebPage");
/// Fuera de cualquier monitor: la ventana tiene que estar «visible» para que
/// Chromium dibuje, pero nadie debe verla ni capturarla.
const OFFSCREEN: i32 = -32000;
/// Sin estos ajustes Chromium deja de dibujar una ventana que no se ve.
const BROWSER_ARGUMENTS: &str = "--disable-features=CalculateNativeWinOcclusion \
     --disable-background-timer-throttling --disable-renderer-backgrounding \
     --disable-backgrounding-occluded-windows --autoplay-policy=no-user-gesture-required";

type CreateEnvironment =
    unsafe extern "system" fn(PCWSTR, PCWSTR, *mut c_void, *mut c_void) -> HRESULT;

/// Lo que entrega la página (en su hilo).
pub enum Frame {
    /// Respuesta a `snapshot`; `None` si falló.
    Snapshot(Option<Image>),
    /// La página cambió (screencast).
    Cast(Image),
}

/// Destino de los frames (en el hilo de la página).
type Frames = Arc<dyn Fn(Frame) + Send + Sync>;

enum Command {
    Snapshot,
    NextFrame,
    Awake(bool),
    Close,
}

/// Confirmaciones del screencast: Chromium no manda el frame siguiente hasta
/// que se confirma el anterior.
/// Chromium deja hasta dos frames sin confirmar; cada confirmación (de la sesión
/// vigente) libera uno.
#[derive(Default)]
struct Screencast {
    /// Sesión del último frame recibido.
    session: String,
    /// Frames recibidos y aún sin confirmar.
    unacked: u32,
    /// `next_frame` llegó sin frames pendientes: se confirma el próximo nada más llegar.
    credit: bool,
}

impl Screencast {
    /// Llega un frame; devuelve la sesión si hay que confirmarlo ya.
    fn arrived(&mut self, session: &str) -> Option<String> {
        self.session = session.to_string();
        if std::mem::take(&mut self.credit) {
            return Some(self.session.clone());
        }
        self.unacked += 1;
        None
    }

    /// `next_frame`: devuelve la sesión si hay un frame que confirmar.
    fn release(&mut self) -> Option<String> {
        if self.unacked == 0 {
            self.credit = true;
            return None;
        }
        self.unacked -= 1;
        Some(self.session.clone())
    }
}

/// Tiempo sin un solo píxel transparente para pasar el screencast a JPEG.
const OPAQUE_BEFORE_JPEG: Duration = Duration::from_secs(2);
/// En JPEG, cada cuánto se comprueba con una instantánea (PNG) que sigue opaca.
const JPEG_RECHECK: Duration = Duration::from_secs(5);
const JPEG_QUALITY: u32 = 90;

/// Formato del screencast. Codificar y decodificar PNG a 1080p es lo que más
/// cuesta, así que una página opaca (sin transparencia que respetar) va en
/// JPEG. Empieza en PNG; si vuelve a aparecer transparencia, PNG para siempre.
#[derive(Default)]
struct Encoding {
    jpeg: bool,
    /// Desde cuándo todos los frames PNG son opacos.
    opaque_since: Option<Instant>,
    checked_at: Option<Instant>,
    checking: bool,
    /// Ya tuvo transparencia estando en JPEG: no vuelve a intentarlo.
    png_only: bool,
}

impl Encoding {
    /// Frame PNG; devuelve `true` si hay que pasar a JPEG.
    fn png_frame(&mut self, opaque: bool, now: Instant) -> bool {
        if self.jpeg || self.png_only || !opaque {
            self.opaque_since = None;
            return false;
        }
        let since = *self.opaque_since.get_or_insert(now);
        if now.duration_since(since) < OPAQUE_BEFORE_JPEG {
            return false;
        }
        self.jpeg = true;
        self.checked_at = Some(now);
        true
    }

    /// Frame en JPEG; devuelve `true` si toca comprobar la transparencia.
    fn recheck_due(&mut self, now: Instant) -> bool {
        let due = self.checked_at.is_none_or(|at| now.duration_since(at) >= JPEG_RECHECK);
        if !self.jpeg || self.checking || !due {
            return false;
        }
        self.checking = true;
        true
    }

    /// Resultado de la comprobación (`None` si falló); devuelve `true` si hay
    /// que volver a PNG.
    fn rechecked(&mut self, opaque: Option<bool>, now: Instant) -> bool {
        self.checking = false;
        self.checked_at = Some(now);
        if !self.jpeg || opaque != Some(false) {
            return false;
        }
        self.jpeg = false;
        self.png_only = true;
        true
    }
}

fn is_opaque(image: &Image) -> bool {
    image.pixels().chunks_exact(4).all(|pixel| pixel[3] == u8::MAX)
}

/// Página abierta. Al soltarla se cierra (sin esperar a su hilo).
pub struct WebPage {
    commands: Sender<Command>,
    thread_id: u32,
    terminated: Arc<AtomicBool>,
}

/// Qué cargar y cómo.
pub struct PageOptions {
    pub url: String,
    pub width: u32,
    pub height: u32,
    /// JavaScript que se ejecuta al crear cada documento (el CSS inyectado).
    pub script: Option<String>,
    /// Carpeta de datos de WebView2 (caché, cookies).
    pub data_dir: std::path::PathBuf,
}

impl WebPage {
    /// Abre la página en su hilo. `on_frame` recibe, en el hilo de la página,
    /// las instantáneas pedidas con `snapshot` y los frames del screencast.
    pub fn open(options: PageOptions, on_frame: impl Fn(Frame) + Send + Sync + 'static) -> Result<Self, String> {
        let (commands, receiver) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let terminated = Arc::new(AtomicBool::new(false));
        let flag = terminated.clone();
        let on_frame: Frames = Arc::new(on_frame);
        std::thread::Builder::new()
            .name("escenaria-webview".into())
            .spawn(move || {
                // SAFETY: sin argumentos; devuelve el id de este hilo.
                let _ = ready_tx.send(unsafe { GetCurrentThreadId() });
                let _com = Com::init_sta();
                if let Err(e) = run(&options, &receiver, flag.clone(), &on_frame) {
                    log::warn!("WebView2: {e}");
                    flag.store(true, Ordering::Release);
                }
            })
            .map_err(|e| format!("hilo de la página: {e}"))?;
        let thread_id = ready_rx.recv().map_err(|_| "el hilo de la página no arrancó".to_string())?;
        Ok(Self { commands, thread_id, terminated })
    }

    /// Pide una instantánea; llega por `on_frame` como `Frame::Snapshot`.
    pub fn snapshot(&self) {
        self.send(Command::Snapshot);
    }

    /// Deja pasar el siguiente frame del screencast (uno por llamada como
    /// mucho): así la página no manda más frames de los que se consumen.
    pub fn next_frame(&self) {
        self.send(Command::NextFrame);
    }

    /// Sin consumidores la página se oculta y Chromium la duerme.
    pub fn set_awake(&self, awake: bool) {
        self.send(Command::Awake(awake));
    }

    /// Se pone a `true` si la página no pudo abrirse o su proceso murió.
    pub fn terminated_flag(&self) -> Arc<AtomicBool> {
        self.terminated.clone()
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            // SAFETY: mensaje sin punteros; si el hilo ya terminó, falla sin efecto.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_COMMANDS, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for WebPage {
    fn drop(&mut self) {
        self.send(Command::Close);
    }
}

/// Todo lo que vive en el hilo de la página.
struct Page {
    window: HWND,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    cast: Rc<Cast>,
}

/// El screencast de una página (en su hilo): confirmaciones y formato.
struct Cast {
    webview: ICoreWebView2,
    width: u32,
    height: u32,
    acks: RefCell<Screencast>,
    encoding: RefCell<Encoding>,
}

impl Cast {
    fn start(&self) {
        let format = if self.encoding.borrow().jpeg {
            format!("\"format\":\"jpeg\",\"quality\":{JPEG_QUALITY}")
        } else {
            "\"format\":\"png\"".to_string()
        };
        let params =
            format!("{{{format},\"everyNthFrame\":1,\"maxWidth\":{},\"maxHeight\":{}}}", self.width, self.height);
        devtools(&self.webview, "Page.startScreencast", &params);
    }

    /// Otro formato: sesión nueva, en la que Chromium vuelve a contar los
    /// frames sin confirmar.
    fn restart(&self) {
        devtools(&self.webview, "Page.stopScreencast", "{}");
        *self.acks.borrow_mut() = Screencast::default();
        self.start();
    }

    fn arrived(&self, session: &str) {
        let arrived = self.acks.borrow_mut().arrived(session);
        if let Some(session) = arrived {
            ack(&self.webview, &session);
        }
    }

    /// Confirma el frame pendiente o, si no hay, deja confirmado el próximo.
    fn release(&self) {
        let release = self.acks.borrow_mut().release();
        if let Some(session) = release {
            ack(&self.webview, &session);
        }
    }

    /// Elige el formato según el frame que acaba de llegar.
    fn adapt(self: &Rc<Self>, image: &Image) {
        let now = Instant::now();
        let jpeg = self.encoding.borrow().jpeg;
        if !jpeg {
            if self.encoding.borrow_mut().png_frame(is_opaque(image), now) {
                log::info!("página opaca: screencast en JPEG");
                self.restart();
            }
            return;
        }
        if self.encoding.borrow_mut().recheck_due(now) {
            let cast = self.clone();
            capture_with(&self.webview, move |image| cast.rechecked(image));
        }
    }

    fn rechecked(&self, image: Option<Image>) {
        let opaque = image.as_ref().map(is_opaque);
        if self.encoding.borrow_mut().rechecked(opaque, Instant::now()) {
            log::info!("la página tiene transparencia: screencast en PNG");
            self.restart();
        }
    }
}

impl Page {
    fn next_frame(&self) {
        self.cast.release();
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: objetos de este hilo, que no se usan después.
        unsafe {
            let _ = self.controller.Close();
            let _ = DestroyWindow(self.window);
        }
    }
}

fn run(
    options: &PageOptions,
    commands: &Receiver<Command>,
    terminated: Arc<AtomicBool>,
    on_frame: &Frames,
) -> Result<(), String> {
    let create = loader()?;
    let window = create_window(options.width, options.height)?;
    let environment = create_environment(create, &options.data_dir)?;
    let page = open_page(window, &environment, options, terminated, on_frame)?;
    message_loop(&page, commands, on_frame);
    Ok(())
}

fn message_loop(page: &Page, commands: &Receiver<Command>, on_frame: &Frames) {
    let mut msg = MSG::default();
    loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Snapshot) => capture(&page.webview, on_frame.clone()),
                Ok(Command::NextFrame) => page.next_frame(),
                Ok(Command::Awake(awake)) => {
                    // SAFETY: controlador de este hilo.
                    let _ = unsafe { page.controller.SetIsVisible(awake) };
                }
                Ok(Command::Close) | Err(TryRecvError::Disconnected) => {
                    // SAFETY: sin argumentos; termina este bucle con WM_QUIT.
                    unsafe { PostQuitMessage(0) };
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        // SAFETY: `msg` es local; sin ventana = todos los mensajes de este hilo.
        if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
            return;
        }
        // SAFETY: `msg` lo acaba de rellenar `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn capture(webview: &ICoreWebView2, on_frame: Frames) {
    capture_with(webview, move |image| on_frame(Frame::Snapshot(image)));
}

/// Instantánea PNG (con transparencia); `done` recibe `None` si falla.
fn capture_with(webview: &ICoreWebView2, done: impl FnOnce(Option<Image>) + 'static) {
    // `done` se llama una sola vez: aquí si la petición falla o en el handler.
    let done = Rc::new(RefCell::new(Some(done)));
    let finish = move |image| {
        if let Some(done) = done.borrow_mut().take() {
            done(image);
        }
    };
    // SAFETY: flujo en memoria nuevo que se libera al soltarlo.
    let Ok(stream) = (unsafe { CreateStreamOnHGlobal(Default::default(), true) }) else {
        finish(None);
        return;
    };
    let written = stream.clone();
    let on_done = finish.clone();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
        on_done(result.ok().and_then(|()| read_png(&written)));
        Ok(())
    }));
    // SAFETY: `stream` y `handler` son objetos COM vivos; WebView2 los retiene.
    if unsafe { webview.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler) }.is_err() {
        finish(None);
    }
}

/// Llama a un método de DevTools sin esperar la respuesta (`params` es JSON).
///
/// Los fallos no se tratan: si el screencast no arranca o una confirmación se
/// pierde, la página deja de mandar frames y el reloj de la fuente sigue con
/// instantáneas y la rehace si dejan de llegar.
fn devtools(webview: &ICoreWebView2, method: &str, params: &str) {
    let (method, params) = (wide(method), wide(params));
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
    // SAFETY: cadenas con NUL vivas durante la llamada (WebView2 las copia).
    let _ = unsafe { webview.CallDevToolsProtocolMethod(PCWSTR(method.as_ptr()), PCWSTR(params.as_ptr()), &handler) };
}

fn ack(webview: &ICoreWebView2, session: &str) {
    devtools(webview, "Page.screencastFrameAck", &format!("{{\"sessionId\":{session}}}"));
}

/// Recibe los frames del screencast y lo arranca al tamaño de la página.
///
/// SAFETY: objetos de este hilo.
unsafe fn start_screencast(page: &Page, on_frame: &Frames) -> Result<(), String> {
    // SAFETY: nombre de evento con NUL, válido durante la llamada.
    let receiver = unsafe { page.webview.GetDevToolsProtocolEventReceiver(w!("Page.screencastFrame")) }
        .map_err(|e| format!("screencast: {e}"))?;
    let (cast, on_frame) = (page.cast.clone(), on_frame.clone());
    let handler = DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut json = windows::core::PWSTR::null();
        // SAFETY: `json` es una salida; WebView2 reserva la cadena con CoTaskMemAlloc.
        unsafe { args.ParameterObjectAsJson(&mut json) }?;
        // SAFETY: cadena terminada en NUL que se libera justo después.
        let text = unsafe { json.to_string() }.unwrap_or_default();
        // SAFETY: memoria de CoTaskMemAlloc que ya no se usa.
        unsafe { CoTaskMemFree(Some(json.0 as *const c_void)) };
        let Some(session) = json_number(&text, "sessionId") else { return Ok(()) };
        cast.arrived(session);
        if let Some(image) = json_string(&text, "data").and_then(base64).and_then(|bytes| draw::decode(&bytes)) {
            cast.adapt(&image);
            on_frame(Frame::Cast(image));
        }
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: `handler` es un objeto COM vivo; WebView2 lo retiene.
    unsafe { receiver.add_DevToolsProtocolEventReceived(&handler, &mut token) }.map_err(|e| format!("screencast: {e}"))?;
    page.cast.start();
    Ok(())
}

/// Número sin signo de `key` en el JSON de un evento de DevTools (sólo dígitos:
/// se vuelve a escribir tal cual en la confirmación).
fn json_number<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = json.split_once(&format!("\"{key}\":"))?.1.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// Cadena de `key` en el JSON de un evento de DevTools, sin desescapar (basta
/// para el base64 de los frames, que no lleva escapes).
fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = json.split_once(&format!("\"{key}\":"))?.1.trim_start().strip_prefix('"')?;
    rest.find('"').map(|end| &rest[..end])
}

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut len = 0u32;
    // SAFETY: primera llamada sólo para saber el tamaño; `text` vive durante ella.
    unsafe { CryptStringToBinaryA(text.as_bytes(), CRYPT_STRING_BASE64, None, &mut len, None, None) }.ok()?;
    let mut bytes = vec![0u8; len as usize];
    // SAFETY: `bytes` mide `len` bytes, los que pide la llamada.
    unsafe { CryptStringToBinaryA(text.as_bytes(), CRYPT_STRING_BASE64, Some(bytes.as_mut_ptr()), &mut len, None, None) }
        .ok()?;
    bytes.truncate(len as usize);
    Some(bytes)
}

/// Decodifica el PNG que dejó `CapturePreview` en `stream`.
fn read_png(stream: &IStream) -> Option<Image> {
    let mut stat = Default::default();
    // SAFETY: `stat` es una salida local; el flujo es de este hilo.
    unsafe { stream.Stat(&mut stat, STATFLAG_NONAME) }.ok()?;
    let len = usize::try_from(stat.cbSize).ok()?;
    let mut bytes = vec![0u8; len];
    let mut read = 0u32;
    // SAFETY: `bytes` mide `len` bytes, los que se piden.
    unsafe {
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        stream.Read(bytes.as_mut_ptr().cast(), len as u32, Some(&mut read)).ok().ok()?;
    }
    bytes.truncate(read as usize);
    draw::decode(&bytes)
}

/// `CreateCoreWebView2EnvironmentWithOptions` de `WebView2Loader.dll`.
fn loader() -> Result<CreateEnvironment, String> {
    static LOADER: OnceLock<Result<usize, String>> = OnceLock::new();
    let address = LOADER.get_or_init(|| {
        let name = wide("WebView2Loader.dll");
        // SAFETY: nombre terminado en NUL; búsqueda restringida (sin carpeta actual
        // ni PATH) para no cargar una DLL plantada.
        let module: HMODULE = unsafe {
            LoadLibraryExW(
                PCWSTR(name.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .or_else(|e| if cfg!(test) { test_loader(&name) } else { Err(e) })
        .map_err(|e| format!("no se encontró WebView2Loader.dll junto al ejecutable ({e})"))?;
        // SAFETY: módulo recién cargado (no se descarga nunca) y nombre ASCII con NUL.
        let proc = unsafe { GetProcAddress(module, windows::core::s!("CreateCoreWebView2EnvironmentWithOptions")) };
        proc.map(|f| f as usize).ok_or_else(|| "WebView2Loader.dll no exporta la función esperada".to_string())
    });
    // SAFETY: la dirección es la de la función exportada, con esta firma.
    address.clone().map(|address| unsafe { std::mem::transmute::<usize, CreateEnvironment>(address) })
}

/// Sólo en las pruebas: Cargo deja sus ejecutables lejos de la DLL que copia
/// `build.rs`, pero pone en el PATH la carpeta de `webview2-com-sys`.
fn test_loader(name: &[u16]) -> windows::core::Result<HMODULE> {
    // SAFETY: nombre terminado en NUL; búsqueda estándar (incluye el PATH).
    unsafe { LoadLibraryExW(PCWSTR(name.as_ptr()), None, Default::default()) }
}

fn create_window(width: u32, height: u32) -> Result<HWND, String> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    // SAFETY: módulo del propio proceso.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let registered = *REGISTERED.get_or_init(|| {
        let class =
            WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance.into(), lpszClassName: WINDOW_CLASS, ..Default::default() };
        // SAFETY: `class` apunta a datos estáticos.
        unsafe { RegisterClassW(&class) != 0 }
    });
    if !registered {
        return Err("no se pudo registrar la clase de ventana".into());
    }
    // SAFETY: clase registrada arriba; sin padre ni menú.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            WINDOW_CLASS,
            w!("Escenaria web"),
            WS_POPUP,
            OFFSCREEN,
            OFFSCREEN,
            width as i32,
            height as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(|e| format!("ventana: {e}"))?;
    // SAFETY: ventana recién creada en este hilo.
    let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
    Ok(window)
}

extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: reenvía el mensaje tal cual al procedimiento por defecto.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn create_environment(create: CreateEnvironment, data_dir: &std::path::Path) -> Result<ICoreWebView2Environment, String> {
    let options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: nadie más usa `options` todavía.
    unsafe { options.set_additional_browser_arguments(BROWSER_ARGUMENTS.into()) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let data_dir = wide(&data_dir.to_string_lossy());
    let (tx, rx) = std::sync::mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: cadenas con NUL vivas durante la llamada; el loader retiene
            // `options` y `handler` lo que necesite.
            unsafe { create(PCWSTR::null(), PCWSTR(data_dir.as_ptr()), options.as_raw(), handler.as_raw()) }
                .ok()
                .map_err(webview2_com::Error::from)
        }),
        Box::new(move |result, environment| {
            result?;
            let _ = tx.send(environment);
            Ok(())
        }),
    )
    .map_err(|e| format!("entorno: {e:?} (¿está instalado el runtime de WebView2?)"))?;
    rx.recv().ok().flatten().ok_or_else(|| "entorno vacío".to_string())
}

fn open_page(
    window: HWND,
    environment: &ICoreWebView2Environment,
    options: &PageOptions,
    terminated: Arc<AtomicBool>,
    on_frame: &Frames,
) -> Result<Page, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let env = environment.clone();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        // SAFETY: ventana de este hilo, viva mientras exista la página.
        Box::new(move |handler| unsafe { env.CreateCoreWebView2Controller(window, &handler) }.map_err(Into::into)),
        Box::new(move |result, controller| {
            result?;
            let _ = tx.send(controller);
            Ok(())
        }),
    )
    .map_err(|e| format!("controlador: {e:?}"))?;
    let controller = rx.recv().ok().flatten().ok_or("controlador vacío")?;
    // SAFETY: todas las llamadas son sobre objetos de este hilo recién creados.
    unsafe {
        let webview = controller.CoreWebView2().map_err(|e| e.to_string())?;
        let cast = Rc::new(Cast {
            webview: webview.clone(),
            width: options.width,
            height: options.height,
            acks: RefCell::default(),
            encoding: RefCell::default(),
        });
        let page = Page { window, webview, controller, cast };
        configure(&page, options)?;
        restrict(&page.webview).map_err(|e| format!("no se pudo restringir la página: {e}"))?;
        let mut token = 0;
        let failed = ProcessFailedEventHandler::create(Box::new(move |_, _| {
            terminated.store(true, Ordering::Release);
            Ok(())
        }));
        page.webview.add_ProcessFailed(&failed, &mut token).map_err(|e| e.to_string())?;
        if let Some(script) = &options.script {
            add_script(&page.webview, script)?;
        }
        let url = wide(&options.url);
        page.webview.Navigate(PCWSTR(url.as_ptr())).map_err(|e| format!("URL no válida: {e}"))?;
        start_screencast(&page, on_frame)?;
        Ok(page)
    }
}

/// Tamaño en píxeles reales (escala 1 sea cual sea el monitor), fondo
/// transparente y sin menús, barra de estado ni herramientas de desarrollo.
///
/// SAFETY: objetos de este hilo.
unsafe fn configure(page: &Page, options: &PageOptions) -> Result<(), String> {
    let bounds = RECT { left: 0, top: 0, right: options.width as i32, bottom: options.height as i32 };
    // SAFETY: ver el requisito de la función.
    unsafe {
        if let Ok(scaled) = page.controller.cast::<ICoreWebView2Controller3>() {
            let _ = scaled.SetShouldDetectMonitorScaleChanges(false);
            let _ = scaled.SetRasterizationScale(1.0);
        }
        page.controller.SetBounds(bounds).map_err(|e| e.to_string())?;
        if let Ok(transparent) = page.controller.cast::<ICoreWebView2Controller2>() {
            let _ = transparent.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 });
        }
        page.controller.SetIsVisible(true).map_err(|e| e.to_string())?;
        let settings = page.webview.Settings().map_err(|e| e.to_string())?;
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetAreDevToolsEnabled(false);
        let _ = settings.SetIsStatusBarEnabled(false);
        // Nadie puede contestar un `alert`: dejaría la página parada para siempre.
        settings.SetAreDefaultScriptDialogsEnabled(false).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Una fuente web sólo se dibuja: nadie la ve ni la maneja. Se le niega todo lo
/// que saldría de la página: ventanas, descargas, permisos (cámara, ubicación…)
/// y abrir otras aplicaciones.
///
/// SAFETY: `webview` es de este hilo.
unsafe fn restrict(webview: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = 0;
    // SAFETY (los cuatro manejadores): WebView2 da argumentos válidos durante la llamada.
    let popups = NewWindowRequestedEventHandler::create(Box::new(|_, args| match args {
        Some(args) => unsafe { args.SetHandled(true) },
        None => Ok(()),
    }));
    let permissions = PermissionRequestedEventHandler::create(Box::new(|_, args| match args {
        Some(args) => unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) },
        None => Ok(()),
    }));
    let downloads = DownloadStartingEventHandler::create(Box::new(|_, args| match args {
        Some(args) => unsafe { args.SetCancel(true).and_then(|()| args.SetHandled(true)) },
        None => Ok(()),
    }));
    let apps = LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| match args {
        Some(args) => unsafe { args.SetCancel(true) },
        None => Ok(()),
    }));
    // SAFETY: ver el requisito de la función; WebView2 retiene los manejadores.
    unsafe {
        webview.add_NewWindowRequested(&popups, &mut token)?;
        webview.add_PermissionRequested(&permissions, &mut token)?;
        webview.cast::<ICoreWebView2_4>()?.add_DownloadStarting(&downloads, &mut token)?;
        // Los runtimes antiguos no lo tienen; ahí Chromium pregunta antes de abrir nada.
        if let Ok(webview) = webview.cast::<ICoreWebView2_18>() {
            webview.add_LaunchingExternalUriScheme(&apps, &mut token)?;
        }
    }
    Ok(())
}

/// Registra el script antes de navegar (así se aplica al primer documento).
/// WebView2 lo ejecuta al crear el documento, cuando aún no hay DOM: se
/// aplaza a `DOMContentLoaded`.
///
/// SAFETY: `webview` es de este hilo.
unsafe fn add_script(webview: &ICoreWebView2, script: &str) -> Result<(), String> {
    let script = wide(&at_document_end(script));
    let webview = webview.clone();
    AddScriptToExecuteOnDocumentCreatedCompletedHandler::wait_for_async_operation(
        // SAFETY: `script` termina en NUL y WebView2 lo copia durante la llamada.
        Box::new(move |handler| {
            unsafe { webview.AddScriptToExecuteOnDocumentCreated(PCWSTR(script.as_ptr()), &handler) }
                .map_err(Into::into)
        }),
        Box::new(|result, _| result),
    )
    .map_err(|e| format!("script: {e:?}"))
}

/// `script` envuelto para ejecutarse con el DOM ya cargado.
fn at_document_end(script: &str) -> String {
    format!(
        "(function(){{var run=function(){{{script}\n}};\
         if(document.readyState==='loading'){{document.addEventListener('DOMContentLoaded',run);}}else{{run();}}}})();"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// BGRA premultiplicado del píxel (`x`, `y`).
    fn pixel(image: &Image, x: usize, y: usize) -> [u8; 4] {
        let at = (y * image.width as usize + x) * 4;
        image.pixels()[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn snapshots_a_transparent_page_with_injected_css() {
        let dir = std::env::temp_dir().join(format!("escenaria-web-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("page.html");
        std::fs::write(&html, "<html><body><div id=box></div></body></html>").unwrap();
        // El cuadro rojo sólo existe si el CSS inyectado se aplica.
        let css = "body{background:transparent;margin:0} #box{width:100px;height:100px;background:#f00}";
        let script = format!(
            "(function(){{var s=document.createElement('style');s.textContent={css:?};\
             (document.head||document.documentElement).appendChild(s);}})();"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let options = PageOptions {
            url: format!("file:///{}", html.to_string_lossy().replace('\\', "/")),
            width: 320,
            height: 240,
            script: Some(script),
            data_dir: dir.join("WebView2"),
        };
        let page = WebPage::open(options, move |frame| {
            if let Frame::Snapshot(image) = frame {
                let _ = tx.send(image);
            }
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let image = loop {
            assert!(Instant::now() < deadline, "la página no llegó a dibujar el cuadro");
            assert!(!page.terminated_flag().load(Ordering::Acquire), "WebView2 no se pudo abrir (ver log)");
            page.snapshot();
            if let Ok(Some(image)) = rx.recv_timeout(Duration::from_secs(5))
                && pixel(&image, 50, 50) == [0, 0, 255, 255]
            {
                break image;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        assert_eq!((image.width, image.height), (320, 240));
        assert_eq!(pixel(&image, 200, 200)[3], 0, "el fondo debe ser transparente");
        drop(page);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pages_cannot_open_windows_or_get_stuck_in_a_dialog() {
        let dir = std::env::temp_dir().join(format!("escenaria-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("page.html");
        // Sólo llega a pintarse de verde si `alert` no bloquea y la ventana se niega.
        std::fs::write(
            &html,
            "<html><body style='margin:0;background:#f00'><script>\
             var popup=window.open('about:blank');alert('hola');\
             if(popup===null)document.body.style.background='#0f0';</script></body></html>",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let options = PageOptions {
            url: format!("file:///{}", html.to_string_lossy().replace('\\', "/")),
            width: 320,
            height: 240,
            script: None,
            data_dir: dir.join("WebView2"),
        };
        let page = WebPage::open(options, move |frame| {
            if let Frame::Snapshot(image) = frame {
                let _ = tx.send(image);
            }
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "la página se quedó parada o abrió una ventana");
            assert!(!page.terminated_flag().load(Ordering::Acquire), "WebView2 no se pudo abrir (ver log)");
            page.snapshot();
            if let Ok(Some(image)) = rx.recv_timeout(Duration::from_secs(5))
                && pixel(&image, 50, 50) == [0, 255, 0, 255]
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        drop(page);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screencast_sends_transparent_frames_at_the_consumer_pace() {
        let dir = std::env::temp_dir().join(format!("escenaria-cast-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("anim.html");
        // Un cuadro rojo que se mueve sin parar sobre fondo transparente.
        std::fs::write(
            &html,
            "<html><body style='background:transparent;margin:0'><div style='width:100px;height:100px;background:#f00;\
             animation:m 1s linear infinite alternate'></div><style>@keyframes m{to{transform:translateX(150px)}}</style></body></html>",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let options = PageOptions {
            url: format!("file:///{}", html.to_string_lossy().replace('\\', "/")),
            width: 320,
            height: 240,
            script: None,
            data_dir: dir.join("WebView2"),
        };
        let page = WebPage::open(options, move |frame| {
            if let Frame::Cast(image) = frame {
                let _ = tx.send(image);
            }
        })
        .unwrap();
        // Primero, que llegue alguno: sin confirmar, Chromium se para tras dos.
        let first = rx.recv_timeout(Duration::from_secs(20)).expect("el screencast no mandó ningún frame");
        assert_eq!((first.width, first.height), (320, 240));
        assert_eq!(pixel(&first, 300, 220)[3], 0, "el fondo debe ser transparente");
        // Al navegar Chromium vuelve a contar, así que pueden llegar un par más,
        // pero luego se para hasta que haya permisos.
        std::thread::sleep(Duration::from_millis(500));
        let _ = rx.try_iter().count();
        std::thread::sleep(Duration::from_millis(500));
        let unpaced = rx.try_iter().count();
        assert_eq!(unpaced, 0, "sin next_frame no deberían llegar más frames");

        // Con next_frame cada 50 ms llegan, como mucho, tantos como permisos.
        let start = Instant::now();
        let mut released = 0;
        while start.elapsed() < Duration::from_secs(2) {
            page.next_frame();
            released += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
        let received = rx.try_iter().count();
        assert!(received >= 10, "el screencast va muy lento: {received} frames en 2 s");
        assert!(received <= released + 2, "llegaron {received} frames con {released} permisos");
        drop(page);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screencast_acks_follow_next_frame() {
        let mut cast = Screencast::default();
        assert_eq!(cast.arrived("1"), None);
        assert_eq!(cast.arrived("1"), None);
        assert_eq!(cast.release().as_deref(), Some("1"));
        assert_eq!(cast.release().as_deref(), Some("1"));
        // Sin frames pendientes, el permiso se guarda para el siguiente.
        assert_eq!(cast.release(), None);
        assert_eq!(cast.arrived("2").as_deref(), Some("2"));
        assert_eq!(cast.arrived("2"), None);
        assert_eq!(cast.release().as_deref(), Some("2"));
    }

    #[test]
    fn opaque_pages_switch_to_jpeg_until_transparency_shows_up() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut encoding = Encoding::default();
        assert!(!encoding.png_frame(true, at(0)));
        // Un frame transparente reinicia la cuenta (p. ej. mientras carga).
        assert!(!encoding.png_frame(false, at(1500)));
        assert!(!encoding.png_frame(true, at(2000)));
        assert!(!encoding.png_frame(true, at(3900)));
        assert!(encoding.png_frame(true, at(4000)));
        assert!(encoding.jpeg);
        // En JPEG se comprueba cada JPEG_RECHECK, una comprobación cada vez.
        assert!(!encoding.recheck_due(at(8000)));
        assert!(encoding.recheck_due(at(9000)));
        assert!(!encoding.recheck_due(at(9500)));
        // Si la comprobación falla o sale opaca, sigue en JPEG.
        assert!(!encoding.rechecked(None, at(9600)));
        assert!(!encoding.recheck_due(at(14000)));
        assert!(encoding.recheck_due(at(14600)));
        assert!(!encoding.rechecked(Some(true), at(14700)));
        assert!(encoding.recheck_due(at(19700)));
        // Con transparencia vuelve a PNG y ya no sale de ahí.
        assert!(encoding.rechecked(Some(false), at(19800)));
        assert!(!encoding.jpeg);
        assert!(!encoding.png_frame(true, at(20000)));
        assert!(!encoding.png_frame(true, at(30000)));
        assert!(!encoding.recheck_due(at(40000)));
    }

    #[test]
    fn opaque_page_keeps_casting_after_switching_to_jpeg() {
        let dir = std::env::temp_dir().join(format!("escenaria-jpeg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("opaque.html");
        // Fondo azul opaco con un cuadro rojo que se mueve sin parar.
        std::fs::write(
            &html,
            "<html><body style='background:#00f;margin:0'><div style='width:100px;height:100px;background:#f00;\
             animation:m 1s linear infinite alternate'></div><style>@keyframes m{to{transform:translateX(150px)}}</style></body></html>",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let options = PageOptions {
            url: format!("file:///{}", html.to_string_lossy().replace('\\', "/")),
            width: 320,
            height: 240,
            script: None,
            data_dir: dir.join("WebView2"),
        };
        let page = WebPage::open(options, move |frame| {
            if let Frame::Cast(image) = frame {
                let _ = tx.send(image);
            }
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(20)).expect("el screencast no mandó ningún frame");
        // Pasada la espera para JPEG, los frames siguen llegando y opacos.
        let start = Instant::now();
        let mut late = Vec::new();
        while start.elapsed() < Duration::from_secs(5) {
            page.next_frame();
            std::thread::sleep(Duration::from_millis(50));
            if start.elapsed() > OPAQUE_BEFORE_JPEG + Duration::from_secs(1) {
                late.extend(rx.try_iter());
            } else {
                let _ = rx.try_iter().count();
            }
        }
        assert!(late.len() >= 10, "tras pasar a JPEG llegaron {} frames", late.len());
        let last = late.last().unwrap();
        assert_eq!((last.width, last.height), (320, 240));
        assert!(is_opaque(last));
        let blue = pixel(last, 300, 220);
        assert!(blue[0] > 200 && blue[2] < 50, "el fondo debe seguir azul: {blue:?}");
        drop(page);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_screencast_events() {
        let json = r#"{"data":"aGVsbG8=","metadata":{"offsetTop":0,"timestamp":12.5},"sessionId": 42}"#;
        assert_eq!(json_number(json, "sessionId"), Some("42"));
        assert_eq!(json_string(json, "data"), Some("aGVsbG8="));
        assert_eq!(base64("aGVsbG8=").as_deref(), Some(&b"hello"[..]));
        // Nada que no sea un número se copia a la confirmación.
        assert_eq!(json_number(r#"{"sessionId":"1}, x"}"#, "sessionId"), None);
        assert_eq!(json_number(json, "falta"), None);
        assert_eq!(base64("no es base64!"), None);
    }
}
