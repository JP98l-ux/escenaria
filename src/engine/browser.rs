//! Fuente de navegador: una página de WebView2 fuera de pantalla
//! cuyos cambios llegan por screencast, como mucho a los fps de la fuente.
//!
//! La página sólo existe mientras alguna escena que se ve la
//! usa, sólo se capturan frames mientras algo los consume, una página colgada
//! o cuyo proceso murió se vuelve a abrir (cada vez esperando más si sigue sin
//! dibujarse) y una página quieta no publica frames repetidos.
//!
//! Cada página tiene su propio hilo (`platform::web`); el reloj de la fuente
//! vive en otro y en cada tick deja pasar un frame del screencast. Una página
//! quieta no manda frames: entonces el reloj pide una instantánea de vez en
//! cuando (la primera imagen y la prueba de que la página sigue viva).

use super::browser_page::{css_script, host_of, same_pixels};
use super::capture::FrameSlot;
use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::BrowserSource;
use parking_lot::Mutex;
use platform::draw::Image;
use platform::web::{Frame, PageOptions, WebPage};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Una instantánea que no termina en este tiempo: la página está colgada.
const SNAPSHOT_STUCK: Duration = Duration::from_secs(5);
/// Instantáneas fallidas seguidas (sin ningún frame bueno entre medias) tras
/// las que se rehace la página.
const FAILING_SNAPSHOTS: u32 = 6;
/// Sin frames del screencast durante este tiempo se pide una instantánea.
/// Cada una cuesta (~1,5 s de trabajo de WebView2 a 1080p): sólo es un latido.
const IDLE_SNAPSHOT: Duration = Duration::from_secs(3);
/// Hasta tener la primera imagen de esta apertura, se insiste más a menudo.
const FIRST_SNAPSHOT_RETRY: Duration = Duration::from_millis(500);
/// Entre dos reaperturas de la misma página; si tras rehacerla sigue sin
/// dibujarse, cada vez se espera el doble (hasta `RECREATE_MAX`).
const RECREATE_EVERY: Duration = Duration::from_secs(10);
const RECREATE_MAX: Duration = Duration::from_secs(300);
/// Tras la caída del proceso de una página que sí dibujaba.
const CRASH_COOLDOWN: Duration = Duration::from_secs(2);
const MIN_SIDE: u32 = 16;
const MAX_SIDE: u32 = 4096;

/// Estado de la página vigente que comparten su hilo y el reloj. Cada apertura
/// crea el suyo: un callback rezagado de una página cerrada no pisa la nueva.
#[derive(Clone)]
struct PageHealth {
    alive: Arc<AtomicBool>,
    /// Instantáneas pedidas que aún no han terminado.
    in_flight: Arc<AtomicU32>,
    /// Instantáneas terminadas (bien o mal) en esta apertura.
    completed: Arc<AtomicU64>,
    /// Instantáneas fallidas seguidas.
    failures: Arc<AtomicU32>,
    /// Frames del screencast recibidos en esta apertura.
    cast: Arc<AtomicU64>,
    /// Frames buenos (instantáneas o screencast) de todas las aperturas.
    drawn: Arc<AtomicU64>,
}

impl PageHealth {
    fn new(drawn: Arc<AtomicU64>) -> Self {
        Self {
            alive: Arc::new(AtomicBool::new(true)),
            in_flight: Arc::default(),
            completed: Arc::default(),
            failures: Arc::default(),
            cast: Arc::default(),
            drawn,
        }
    }

    /// Cuántas cosas ha contestado la página en esta apertura.
    fn heard(&self) -> u64 {
        self.completed.load(Ordering::Acquire) + self.cast.load(Ordering::Acquire)
    }
}

/// Página abierta y su estado. Al soltarla se cierra.
struct OpenPage {
    page: WebPage,
    health: PageHealth,
}

impl Drop for OpenPage {
    fn drop(&mut self) {
        self.health.alive.store(false, Ordering::Release);
    }
}

/// Sesión de captura de una página. Al soltarla se cierra la página.
pub struct BrowserCapture {
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    /// `active`: hay alguien consumiendo frames (preview visible o emisión).
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ticker = Ticker { source: source.clone(), slot, active, stop: stop.clone(), drawn: Arc::default() };
        let spawned = std::thread::Builder::new().name("escenaria-browser".into()).spawn(move || ticker.run());
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo de la fuente de navegador: {e}");
        }
        Self { stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Reloj de la fuente: pide instantáneas y vigila la página.
struct Ticker {
    source: BrowserSource,
    slot: Arc<FrameSlot>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    drawn: Arc<AtomicU64>,
}

/// Cuándo toca una instantánea: la página quieta no manda frames por screencast.
struct Idle {
    /// Respuestas de la página vistas y cuándo llegó la última.
    heard: u64,
    heard_at: Option<Instant>,
    /// Frames buenos que había al abrir la página.
    drawn_at_open: u64,
}

impl Idle {
    fn new(drawn_at_open: u64) -> Self {
        Self { heard: 0, heard_at: None, drawn_at_open }
    }

    /// `heard`: respuestas de la página hasta ahora; `drew`: ya dibujó en esta apertura.
    fn snapshot_due(&mut self, heard: u64, drew: bool, now: Instant) -> bool {
        if heard != self.heard {
            (self.heard, self.heard_at) = (heard, Some(now));
        }
        let wait = if drew { IDLE_SNAPSHOT } else { FIRST_SNAPSHOT_RETRY };
        self.heard_at.is_none_or(|at| now.saturating_duration_since(at) >= wait)
    }
}

/// Cuándo se rehízo la página por última vez y cuánto esperar a la siguiente.
struct Recreation {
    at: Option<Instant>,
    wait: Duration,
    drawn_then: u64,
}

impl Ticker {
    fn run(self) {
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(self.source.fps.clamp(1, 60)));
        let mut page = self.open();
        let mut recreation = Recreation { at: None, wait: RECREATE_EVERY, drawn_then: 0 };
        // Última vez que la página avanzó: terminó una instantánea, se empezó
        // a pedir sin ninguna en curso o no se pedían.
        let (mut next, mut awake, mut progress_at, mut seen) = (Instant::now(), true, Instant::now(), 0);
        // Última vez que la página contestó algo (para el latido) y frames
        // buenos que había al abrirla (para saber si ya dibujó en esta apertura).
        let mut idle = Idle::new(self.drawn.load(Ordering::Relaxed));
        while !self.stop.load(Ordering::Relaxed) {
            next += interval;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now;
            }
            // Sin consumidores (ventana oculta y sin emisión) la página se duerme.
            let consuming = self.active.load(Ordering::Relaxed);
            if consuming != awake {
                awake = consuming;
                if let Some(open) = &page {
                    open.page.set_awake(consuming);
                }
            }
            let now = Instant::now();
            let completed = page.as_ref().map_or(0, |open| open.health.completed.load(Ordering::Acquire));
            if !consuming || completed != seen {
                // La espera de una instantánea sólo cuenta mientras se piden.
                (progress_at, seen) = (now, completed);
            }
            if !consuming {
                continue;
            }
            if let Some(why) = self.trouble(page.as_ref(), now, progress_at)
                && self.due(&mut recreation, why, now)
            {
                log::warn!("La fuente de navegador de {} {why}: se vuelve a abrir", host_of(&self.source.url));
                drop(page.take());
                page = self.open();
                (progress_at, seen) = (now, 0);
                idle = Idle::new(self.drawn.load(Ordering::Relaxed));
                continue;
            }
            let Some(open) = &page else { continue };
            open.page.next_frame();
            let drew = self.drawn.load(Ordering::Relaxed) != idle.drawn_at_open;
            // Sólo el reloj suma: comprobar y sumar no compiten entre sí.
            if idle.snapshot_due(open.health.heard(), drew, now)
                && open.health.in_flight.load(Ordering::Acquire) == 0
            {
                open.health.in_flight.fetch_add(1, Ordering::AcqRel);
                progress_at = now;
                open.page.snapshot();
            }
        }
    }

    /// Por qué hay que rehacer la página, si hay que hacerlo.
    fn trouble(&self, page: Option<&OpenPage>, now: Instant, progress_at: Instant) -> Option<&'static str> {
        let Some(open) = page else { return Some("no se pudo abrir") };
        if open.page.terminated_flag().load(Ordering::Acquire) {
            Some("cerró su proceso web")
        } else if open.health.in_flight.load(Ordering::Acquire) > 0
            && now.saturating_duration_since(progress_at) >= SNAPSHOT_STUCK
        {
            Some("no responde")
        } else if open.health.failures.load(Ordering::Relaxed) >= FAILING_SNAPSHOTS {
            Some("dejó de dibujarse")
        } else {
            None
        }
    }

    /// ¿Toca rehacerla ya? Si desde la última vez no dibujó nada, cada espera
    /// dobla la anterior; una caída tras haber dibujado se reintenta pronto.
    fn due(&self, recreation: &mut Recreation, why: &str, now: Instant) -> bool {
        let drawn_now = self.drawn.load(Ordering::Relaxed);
        let drew = drawn_now != recreation.drawn_then;
        let cooldown = if drew && why == "cerró su proceso web" { CRASH_COOLDOWN } else { recreation.wait };
        if recreation.at.is_some_and(|at| now.saturating_duration_since(at) < cooldown) {
            return false;
        }
        recreation.wait = if recreation.at.is_some() && !drew { (recreation.wait * 2).min(RECREATE_MAX) } else { RECREATE_EVERY };
        recreation.drawn_then = drawn_now;
        recreation.at = Some(now);
        true
    }

    fn open(&self) -> Option<OpenPage> {
        let url = self.source.resolved_url()?;
        let (width, height) =
            (self.source.width.clamp(MIN_SIDE, MAX_SIDE), self.source.height.clamp(MIN_SIDE, MAX_SIDE));
        let pool = BufferPool::new(width, height, platform::cv::format::BGRA, ColorMatrix::Bt709)?;
        let health = PageHealth::new(self.drawn.clone());
        let options = PageOptions {
            url,
            width,
            height,
            script: (!self.source.css.trim().is_empty()).then(|| css_script(&self.source.css)),
            data_dir: data_dir(),
        };
        let receiver = Receiver { pool, slot: self.slot.clone(), health: health.clone(), last: Mutex::new(None) };
        match WebPage::open(options, move |frame| receiver.receive(frame)) {
            Ok(page) => Some(OpenPage { page, health }),
            Err(e) => {
                log::warn!("No se pudo abrir la fuente de navegador de {}: {e}", host_of(&self.source.url));
                None
            }
        }
    }
}

/// Recibe los frames en el hilo de la página y publica los nuevos.
struct Receiver {
    pool: BufferPool,
    slot: Arc<FrameSlot>,
    health: PageHealth,
    last: Mutex<Option<PixelBuffer>>,
}

impl Receiver {
    fn receive(&self, frame: Frame) {
        let health = &self.health;
        match frame {
            Frame::Snapshot(image) => {
                self.show(image);
                health.completed.fetch_add(1, Ordering::Release);
                let _ = health.in_flight.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            }
            Frame::Cast(image) => {
                self.show(Some(image));
                health.cast.fetch_add(1, Ordering::Release);
            }
        }
    }

    fn show(&self, image: Option<Image>) {
        let health = &self.health;
        if !health.alive.load(Ordering::Acquire) {
            return;
        }
        match image.and_then(|image| self.copy(&image)) {
            Some(frame) => {
                health.failures.store(0, Ordering::Relaxed);
                health.drawn.fetch_add(1, Ordering::Relaxed);
                self.publish(frame);
            }
            None => {
                health.failures.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Una página quieta da la misma imagen: no se publica y el compositor no
    /// recompone ni repinta el preview por ella.
    fn publish(&self, frame: PixelBuffer) {
        let size = (frame.width(), frame.height());
        let mut last = self.last.lock();
        if last.as_ref().is_some_and(|previous| same_pixels(previous, &frame, size)) {
            return;
        }
        *last = Some(frame.clone());
        self.slot.publish(frame);
    }

    /// Copia la instantánea (BGRA premultiplicado) a un buffer del pool.
    fn copy(&self, image: &Image) -> Option<PixelBuffer> {
        let mut buffer = self.pool.next_mut()?;
        {
            let mut lock = buffer.lock()?;
            let plane = lock.plane_mut(0)?;
            if (image.width as usize, image.height as usize) != (plane.width, plane.height) {
                return None;
            }
            let row = plane.width * 4;
            for (y, source) in image.pixels().chunks_exact(row).enumerate() {
                plane.data.get_mut(y * plane.stride..y * plane.stride + row)?.copy_from_slice(source);
            }
        }
        Some(buffer.into_shared())
    }
}

/// Caché y cookies de las páginas: en los datos locales del usuario (junto al
/// ejecutable no se puede escribir si la app está en Archivos de programa).
fn data_dir() -> std::path::PathBuf {
    dirs::data_local_dir().unwrap_or_else(std::env::temp_dir).join("Escenaria").join("WebView2")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_only_while_the_page_is_quiet() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut idle = Idle::new(0);
        // Recién abierta: enseguida, y reintentos rápidos hasta la primera imagen.
        assert!(idle.snapshot_due(0, false, at(0)));
        assert!(!idle.snapshot_due(1, false, at(100)));
        assert!(idle.snapshot_due(1, false, at(600)));
        // Ya dibujó y el screencast manda frames: ninguna instantánea.
        assert!(!idle.snapshot_due(2, true, at(1_000)));
        assert!(!idle.snapshot_due(3, true, at(3_500)));
        assert!(!idle.snapshot_due(4, true, at(6_000)));
        // Página quieta: un latido cada `IDLE_SNAPSHOT`.
        assert!(!idle.snapshot_due(4, true, at(8_900)));
        assert!(idle.snapshot_due(4, true, at(9_000)));
    }
}
