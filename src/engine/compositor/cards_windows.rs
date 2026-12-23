// Tarjetas e imágenes de Windows: DirectWrite para medir y dibujar el texto,
// Direct2D para pintar las tarjetas y WIC para las imágenes (`platform::draw`).
// Se incluye en `compositor.rs` con `include!`; el maquetado está en `cards.rs`.
//
// Las fuentes son las de Windows (Segoe UI, Consolas,
// Georgia; no hay una redondeada) y la sombra de las tarjetas del feed de chat
// se calcula en CPU (`draw::Bitmap::add_drop_shadow`).

use platform::draw;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Size {
    width: f64,
    height: f64,
}

impl Size {
    fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    origin: Point,
    size: Size,
}

impl Rect {
    fn new(origin: Point, size: Size) -> Self {
        Self { origin, size }
    }
}

type Font = draw::Font;
type CardBitmap = draw::Image;

/// Texto medido; su caja empieza en el origen.
struct TextBlock {
    content: draw::Text,
    extent: Rect,
}

fn text_block(text: &str, font: &Font, rgb: u32) -> Option<TextBlock> {
    let content = draw::Text::new(text, font, rgb)?;
    let extent = Rect::new(Point::default(), Size::new(content.width, content.height));
    Some(TextBlock { content, extent })
}

fn draw_weight(weight: FontWeight) -> draw::Weight {
    match weight {
        FontWeight::Regular => draw::Weight::Regular,
        FontWeight::Medium => draw::Weight::Medium,
        FontWeight::Semibold => draw::Weight::Semibold,
        FontWeight::Bold => draw::Weight::Bold,
        FontWeight::Black => draw::Weight::Black,
    }
}

fn draw_family(font: CountdownFont) -> draw::Family {
    match font {
        CountdownFont::System => draw::Family::System,
        CountdownFont::Mono => draw::Family::Mono,
        CountdownFont::Rounded => draw::Family::Rounded,
        CountdownFont::Serif => draw::Family::Serif,
    }
}

fn font(family: CountdownFont, size: f64, weight: FontWeight, tabular: bool) -> Font {
    Font { family: draw_family(family), size, weight: draw_weight(weight), tabular }
}

fn bold_font(size: f64) -> Font {
    font(CountdownFont::System, size, FontWeight::Bold, false)
}

fn system_font(size: f64, weight: FontWeight) -> Font {
    font(CountdownFont::System, size, weight, false)
}

/// Fuente de la cuenta atrás, siempre con cifras de ancho fijo.
fn countdown_font(style: &CountdownStyle) -> Font {
    font(style.font, style.size.clamp(4.0, 2000.0) as f64, style.weight.into(), true)
}

fn alert_font(family: CountdownFont, size: f64, weight: FontWeight) -> Font {
    font(family, size, weight, false)
}

fn bitmap_size(image: &CardBitmap) -> (f64, f64) {
    (f64::from(image.width), f64::from(image.height))
}

fn decode_bitmap(bytes: &[u8]) -> Option<CardBitmap> {
    draw::decode(bytes)
}

/// DirectWrite y Direct2D valen en cualquier hilo: no hace falta serializar.
fn text_context<T>(work: impl FnOnce() -> T) -> T {
    work()
}

/// Pinta `card` (origen abajo a la izquierda) en un lienzo de Direct2D (origen arriba).
fn paint_card(canvas: &draw::Canvas, card: &Card) {
    let top = |y: f64, height: f64| card.size.1 - y - height;
    for Fill { rect, rgb, alpha, radius } in &card.fills {
        let y = top(rect.origin.y, rect.size.height);
        canvas.fill_rounded(rect.origin.x, y, rect.size.width, rect.size.height, *radius, *rgb, *alpha);
    }
    for CardImage { image, rect, radius } in &card.images {
        let y = top(rect.origin.y, rect.size.height);
        canvas.draw_image(image, rect.origin.x, y, rect.size.width, rect.size.height, *radius);
    }
    for (block, origin) in &card.texts {
        canvas.draw_text(&block.content, origin.x, top(origin.y, block.extent.size.height));
    }
}

/// Los píxeles de `card` (BGRA premultiplicado).
fn card_bitmap(card: &Card) -> Option<draw::Bitmap> {
    let (w, h) = (card.size.0.ceil(), card.size.1.ceil());
    if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
        return None;
    }
    let canvas = draw::Canvas::new(w as u32, h as u32)?;
    paint_card(&canvas, card);
    let mut bitmap = canvas.finish()?;
    // Las tarjetas con sombra no llevan relleno: se sombrea todo lo pintado.
    if card.shadow > 0.0 {
        bitmap.add_drop_shadow(card.shadow, card.shadow * SHADOW_DROP, SHADOW_ALPHA);
    }
    Some(bitmap)
}

/// Bajada de la sombra respecto a su desenfoque, y su opacidad.
const SHADOW_DROP: f64 = 0.25;
const SHADOW_ALPHA: f64 = 0.9;

fn rasterize_card_with_pool(card: &Card, cached_pool: &mut Option<BufferPool>) -> Option<PixelBuffer> {
    let bitmap = card_bitmap(card)?;
    let (w, h) = (bitmap.width() as u32, bitmap.height() as u32);
    if cached_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
        *cached_pool = Some(BufferPool::new(w, h, platform::cv::format::BGRA, ColorMatrix::Bt709)?);
    }
    let mut buffer = cached_pool.as_ref()?.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        for y in 0..bitmap.height() {
            let row = bitmap.row(y)?;
            let start = y * plane.stride;
            plane.data.get_mut(start..start + row.len())?.copy_from_slice(row);
        }
    }
    Some(buffer.into_shared())
}

/// Copia una imagen decodificada a un buffer BGRA.
fn image_buffer(image: &draw::Image) -> Option<PixelBuffer> {
    let pool = BufferPool::new(image.width, image.height, platform::cv::format::BGRA, ColorMatrix::Bt709)?;
    let mut buffer = pool.next_mut()?;
    {
        let mut lock = buffer.lock()?;
        let plane = lock.plane_mut(0)?;
        let row = image.width as usize * 4;
        for (y, source) in image.pixels().chunks_exact(row).enumerate() {
            let start = y * plane.stride;
            plane.data.get_mut(start..start + row)?.copy_from_slice(source);
        }
    }
    Some(buffer.into_shared())
}

fn is_image_file(path: &str) -> bool {
    !path.is_empty() && std::path::Path::new(path).is_file()
}

/// Tamaño en píxeles de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    if !is_image_file(path) {
        return None;
    }
    draw::image_size(path).map(|(w, h)| (w as f32, h as f32))
}

/// Hilo de fondo que ejecuta trabajos en orden (con sus fábricas de dibujo ya creadas).
struct Worker(std::sync::Mutex<Option<std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>>>);

impl Worker {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    fn run(&self, name: &str, job: Box<dyn FnOnce() + Send>) {
        let mut sender = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Si el hilo terminó (o no existía), se crea otro.
        let job = match sender.as_ref() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            for job in rx {
                job();
            }
        });
        match spawned {
            Ok(_) => {
                let _ = tx.send(job);
                *sender = Some(tx);
            }
            Err(e) => log::warn!("No se pudo crear el hilo {name}: {e}"),
        }
    }
}

static IMAGE_WORKER: Worker = Worker::new();
static FEED_WORKER: Worker = Worker::new();

/// Decodifica una imagen de archivo en un hilo propio y manda el resultado por
/// `tx` (`None` si no se pudo leer).
fn decode_image_async(path: String, tx: std::sync::mpsc::SyncSender<Option<PixelBuffer>>) {
    IMAGE_WORKER.run(
        "escenaria-images",
        Box::new(move || {
            let buffer = if is_image_file(&path) { draw::decode_file(&path).as_ref().and_then(image_buffer) } else { None };
            let _ = tx.send(buffer);
        }),
    );
}

// ---------- Lo que pide el feed de chat (`chat_feed.rs`) ----------

type FeedFont = Font;
type FeedBitmap = draw::Bitmap;

/// Fuentes normal y negrita de los mensajes del feed.
fn feed_fonts(size: f64, family: CountdownFont) -> Option<(FeedFont, FeedFont)> {
    Some((font(family, size, FontWeight::Regular, false), font(family, size, FontWeight::Bold, false)))
}

fn line_block(text: &str, font: &FeedFont, rgb: u32) -> Option<TextBlock> {
    text_block(text, font, rgb)
}

/// Prepara columnas del feed en segundo plano.
fn spawn_feed_work(work: impl FnOnce() + Send + 'static) {
    FEED_WORKER.run("escenaria-chat-feed", Box::new(work));
}

#[cfg(test)]
fn autorelease<T>(work: impl FnOnce() -> T) -> T {
    work()
}
