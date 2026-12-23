//! Composición de la escena: resuelve cada escena en capas (posición, recorte,
//! máscaras, sombras, chat, cuentas atrás…) y las renderiza en la GPU.
//!
//! Se incluyen con `include!`, en este mismo módulo, para compartir sus tipos
//! privados:
//! - render: Direct3D 11 (`compositor/d3d11.rs`);
//! - tarjetas e imágenes (textos, cuentas atrás, chat, archivos): el maquetado
//!   en `compositor/cards.rs`; medir, pintar y decodificar, con
//!   Direct2D/DirectWrite/WIC en `compositor/cards_windows.rs`.

mod chat_feed;
mod twitch_alerts;

include!("compositor/cards.rs");
include!("compositor/d3d11.rs");
include!("compositor/cards_windows.rs");

use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::{
    ChatHighlight, ChatMessage, ChatOverlayStyle, Countdown, CountdownFont, CountdownStyle, CountdownWeight, Mask, Scene, Source,
    SourceKind, TwitchAlert, TwitchAlertEvent, TwitchAlertStyle, contain,
};
use std::collections::HashMap;

#[derive(Clone)]
enum LayerContent {
    Color(u32),
    Frame(LayerFrame),
    /// Planos recién renderizados en el mismo envío a la GPU.
    Rendered([Texture; 2], Format),
}

#[derive(Clone)]
enum LayerFrame {
    Live(PixelBuffer),
    Raster(std::rc::Rc<Raster>),
}

impl LayerFrame {
    fn buffer(&self) -> &PixelBuffer {
        match self {
            Self::Live(frame) => frame,
            Self::Raster(image) => &image.buffer,
        }
    }
}

/// Una textura por imagen visible, compartida entre los dos lienzos.
/// Vive exactamente lo que la imagen rasterizada, nunca retiene una captura.
struct Raster {
    buffer: PixelBuffer,
    texture: std::cell::OnceCell<Texture>,
}

/// Forma a la que se recorta una capa (px de lienzo).
#[derive(Clone, Copy)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

#[derive(Clone, Default)]
struct LayerFx {
    /// Recorta a esta forma (y dibuja su borde).
    shape: Option<Shape>,
    /// Capa de sombra: desenfoque (px de lienzo) y opacidad. Usa `shape`
    /// como forma.
    shadow: Option<(f32, f32)>,
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    content: LayerContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    /// Parte del contenido que se dibuja (u0, v0, u1, v1).
    region: [f32; 4],
    fx: LayerFx,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Formato de color del buffer de destino.
#[derive(Clone, Copy)]
struct Format {
    matrix: ColorMatrix,
    video_range: bool,
}

impl Format {
    /// El mismo color opaco que escribe to_target, para el clear de cada plano.
    fn background(self, rgb: u32) -> [f64; 3] {
        let r = ((rgb >> 16) & 255) as f32 / 255.0;
        let g = ((rgb >> 8) & 255) as f32 / 255.0;
        let b = (rgb & 255) as f32 / 255.0;
        let (y, cb, cr) = match self.matrix {
            ColorMatrix::Bt709 => {
                let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (y, (b - y) / 1.8556, (r - y) / 1.5748)
            }
            ColorMatrix::Bt601 => {
                let y = 0.299 * r + 0.587 * g + 0.114 * b;
                (y, (b - y) / 1.772, (r - y) / 1.402)
            }
        };
        if self.video_range {
            [16.0 / 255.0 + y * (219.0 / 255.0), 128.0 / 255.0 + cb * (224.0 / 255.0), 128.0 / 255.0 + cr * (224.0 / 255.0)].map(f64::from)
        } else {
            [y, 0.5 + cb, 0.5 + cr].map(f64::from)
        }
    }
}

/// Dónde se renderiza: la salida de programa (lienzo completo, para el
/// codificador) o el preview (al tamaño exacto en pantalla).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

impl Target {
    fn format(self) -> Format {
        match self {
            Target::Program => Format { matrix: ColorMatrix::Bt709, video_range: true },
            Target::Preview(..) => Format { matrix: ColorMatrix::Bt601, video_range: false },
        }
    }
}

struct CachedImage {
    kind: SourceKind,
    detail: ImageDetail,
    raster: Option<std::rc::Rc<Raster>>,
    /// Desde cuándo no se ve en ningún lienzo (ver `Compositor::retain_sources`).
    hidden_since: Option<std::time::Instant>,
    /// Imagen de archivo que se está preparando en otro hilo (ver `Compositor::file_image`).
    loading: Option<std::sync::mpsc::Receiver<Option<PixelBuffer>>>,
}

/// Memoria para imágenes y textos que ya no se ven. Volver a su escena no los
/// rasteriza otra vez en el hilo de composición (un archivo grande costaba
/// varios frames al cambiar de escena en directo). Se sueltan los que llevan
/// más tiempo ocultos.
const HIDDEN_IMAGES_BYTES: u64 = 256 * 1024 * 1024;

/// Suelta las imágenes ocultas más antiguas hasta que las ocultas ocupen como
/// mucho `budget` bytes.
fn evict_hidden(cache: &mut HashMap<u64, Vec<CachedImage>>, budget: u64) {
    let mut hidden: Vec<(std::time::Instant, u64, u64)> = cache.iter()
        .flat_map(|(id, entries)| entries.iter().filter_map(move |e| {
            let raster = e.raster.as_ref()?;
            Some((e.hidden_since?, *id, raster.buffer.width() as u64 * raster.buffer.height() as u64 * 4))
        }))
        .collect();
    let mut bytes: u64 = hidden.iter().map(|(.., size)| size).sum();
    hidden.sort_by_key(|(since, ..)| *since);
    for (_, id, size) in hidden {
        if bytes <= budget {
            break;
        }
        if let Some(entries) = cache.get_mut(&id) {
            entries.retain(|e| e.hidden_since.is_none());
            if entries.is_empty() {
                cache.remove(&id);
            }
        }
        bytes = bytes.saturating_sub(size);
    }
}

// Estado visible que no forma parte de la configuración de la fuente.
#[derive(PartialEq)]
enum ImageDetail {
    Static,
    Countdown { seconds: u64, finished: bool },
    Chat(std::sync::Arc<ChatHighlight>, f32),
    TwitchAlert(std::sync::Arc<TwitchAlert>, f32),
}

/// Imágenes ya rasterizadas (archivos, textos, cuentas atrás, chat) por fuente.
/// La comparten los dos lienzos: una imagen no se rasteriza ni se guarda dos
/// veces. `loaded_seq` sube cuando termina una carga en segundo plano para que
/// ambos lienzos se enteren aunque el primero ya consumiera el receptor.
#[derive(Default)]
struct SharedImages {
    entries: HashMap<u64, Vec<CachedImage>>,
    loaded_seq: u64,
}

impl std::ops::Deref for SharedImages {
    type Target = HashMap<u64, Vec<CachedImage>>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for SharedImages {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

type ImageCache = std::rc::Rc<std::cell::RefCell<SharedImages>>;


pub struct Compositor {
    gpu: Gpu,
    canvas: (u32, u32),
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
    card_pool: Option<BufferPool>,
    cache: ImageCache,
    seen_loaded_seq: u64,
    /// Tamaño nativo de cada fuente (según el último frame o recurso cargado).
    pub native_sizes: HashMap<u64, (f32, f32)>,
    sizes_changed: bool,
    /// Mensaje del chat que pintan las fuentes «Chat individual»; sin él no se ven.
    chat: Option<std::sync::Arc<ChatHighlight>>,
    /// Cuándo empieza a entrar ese mensaje (al acabar de irse el anterior).
    chat_since: Option<std::time::Instant>,
    /// Mensaje que se está yendo, desde cuándo y dónde estaba.
    chat_leaving: Option<(std::sync::Arc<ChatHighlight>, std::time::Instant, ChatPose)>,
    /// Instante del fotograma que se compone: con él avanzan las animaciones del
    /// mensaje, a pasos iguales aunque la composición empiece antes o después.
    clock: std::time::Instant,
    /// Queda por renderizar al menos el fotograma final reposado (ya dentro o ya fuera).
    chat_settling: bool,
    /// Dónde queda la tarjeta de ese mensaje en el lienzo (x, y, ancho, alto), ya reposada.
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    /// Fuentes «Chat» que se ven en este lienzo y los mensajes que muestran.
    feeds: HashMap<u64, chat_feed::Feed>,
    feed_messages: std::sync::Arc<Vec<ChatMessage>>,
    /// En directo no se enseñan los mensajes de ejemplo.
    feed_live: bool,
    /// Alerta que pintan las fuentes «Alertas de Twitch».
    alert: twitch_alerts::Shown,
    /// Capas de esas fuentes del último `compose`: no entran en la salida común
    /// (ver `take_twitch_layers`).
    twitch_layers: Vec<Layer>,
    twitch_preview_only: bool,
}

impl Compositor {
    pub fn new(resources: GpuResources) -> Self {
        Self {
            gpu: Gpu::new(resources),
            canvas: (0, 0),
            out_pool: None,
            preview_pool: None,
            card_pool: None,
            cache: ImageCache::default(),
            seen_loaded_seq: 0,
            native_sizes: HashMap::new(),
            sizes_changed: false,
            chat: None,
            chat_since: None,
            chat_leaving: None,
            clock: std::time::Instant::now(),
            chat_settling: false,
            chat_rect: None,
            feeds: HashMap::new(),
            feed_messages: Default::default(),
            feed_live: false,
            alert: Default::default(),
            twitch_layers: Vec::new(),
            twitch_preview_only: false,
        }
    }

    /// Dispositivo de GPU con el que compone.
    pub fn renderer(&self) -> super::gpu::Renderer {
        self.gpu.renderer()
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        if self.canvas != (width, height) {
            self.canvas = (width, height);
            self.out_pool = None;
        }
    }

    pub fn release_unused_pools(&mut self, program: bool, preview: bool) {
        if !program {
            self.out_pool = None;
        }
        if !preview {
            self.preview_pool = None;
        }
        if !program && !preview {
            self.card_pool = None;
            self.feeds.clear();
            self.gpu.release_unused();
        }
    }

    /// Al acabar el fundido sólo sobran los buffers intermedios. El pool
    /// conserva las superficies que sigue usando el preview o el codificador.
    pub fn finish_transition(&self) {
        for pool in self.out_pool.iter().chain(&self.preview_pool) {
            pool.release_unused();
        }
    }

    /// Usa la caché de imágenes de `other` (deben componer en el mismo hilo).
    pub fn share_images(&mut self, other: &Compositor) {
        self.cache = other.cache.clone();
    }

    /// Ambos lienzos están inactivos. Al despertar se resolverá la escena actual.
    pub fn clear_images(&self) {
        self.cache.borrow_mut().clear();
    }

    /// Conserva el tamaño de las fuentes de ambas escenas para el editor.
    /// Sólo los ids con valor true siguen mostrando una imagen en algún lienzo.
    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, chat: Option<std::sync::Arc<ChatHighlight>>) {
        self.feeds.retain(|id, _| keep.get(id) == Some(&true));
        let chat_changed = self.chat != chat;
        let now = std::time::Instant::now();
        let same_message = matches!((&self.chat, &chat), (Some(old), Some(new)) if old.key == new.key);
        if chat_changed && !same_message {
            let pose = self.chat_entrance();
            if let Some(old) = self.chat.take().filter(|_| pose.opacity > 0.0) {
                self.chat_leaving = Some((old, self.clock, pose));
            }
            let free = self.chat_leaving.as_ref().map_or(self.clock, |(_, since, _)| self.clock.max(*since + CHAT_EXIT));
            self.chat_since = chat.is_some().then_some(free);
            self.chat_settling = true;
        }
        self.chat = chat;
        let mut cache = self.cache.borrow_mut();
        cache.retain(|id, entries| {
            if keep.get(id) == Some(&true) {
                entries.iter_mut().for_each(|e| e.hidden_since = None);
                return true;
            }
            // Las cuentas atrás y el chat cambian solos: no merece la pena guardarlos.
            entries.retain(|e| e.detail == ImageDetail::Static && e.raster.is_some());
            entries.iter_mut().for_each(|e| _ = e.hidden_since.get_or_insert(now));
            !entries.is_empty()
        });
        evict_hidden(&mut cache, HIDDEN_IMAGES_BYTES);
        drop(cache);
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.sizes_changed |= self.native_sizes.len() != previous;
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    /// Resuelve la escena en una lista de capas (no renderiza aún).
    #[cfg(test)]
    pub fn compose(&mut self, scene: &Scene, frame_for: impl FnMut(usize) -> Option<PixelBuffer>) -> Vec<Layer> {
        self.compose_at(scene, crate::config::now_ms(), frame_for)
    }

    pub fn compose_at(
        &mut self,
        scene: &Scene,
        now_ms: u64,
        mut frame_for: impl FnMut(usize) -> Option<PixelBuffer>,
    ) -> Vec<Layer> {
        self.seen_loaded_seq = self.cache.borrow().loaded_seq;
        self.chat_rect = None;
        let mut layers = Vec::with_capacity(scene.sources.len());
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                // Puede seguir viéndose en el otro lienzo: aquí ya no hay que prepararla.
                self.feeds.remove(&source.id);
                continue;
            }
            let frame = match &source.kind {
                SourceKind::TwitchAlerts(style) => {
                    self.compose_twitch_alerts(source, style);
                    continue;
                }
                SourceKind::ChatFeed(style) => {
                    self.note_size(source.id, (source.w, source.h));
                    let feed = self.feeds.entry(source.id).or_insert_with(|| chat_feed::Feed::new(style));
                    feed.draw(source, style, self.feed_live, &mut layers);
                    continue;
                }
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
                    layers.push(Layer {
                        content: LayerContent::Color(*rgb),
                        x: source.x,
                        y: source.y,
                        w: source.w,
                        h: source.h,
                        opacity: source.opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Image { path } => {
                    let loaded = self.file_image(source, path);
                    self.seen_loaded_seq = self.cache.borrow().loaded_seq;
                    loaded.map(LayerFrame::Raster)
                }
                SourceKind::Text { text, size, rgb } => {
                    self.cached(source, ImageDetail::Static, |this| {
                        text_context(|| this.rasterize_card_pooled(&text_card(text, *size, *rgb)?))
                    })
                    .map(LayerFrame::Raster)
                }
                SourceKind::Countdown(countdown) => {
                    let detail = ImageDetail::Countdown {
                        seconds: countdown.remaining_secs(now_ms),
                        finished: countdown.is_finished(now_ms),
                    };
                    self.cached(source, detail, |this| {
                        text_context(|| {
                            this.rasterize_card_pooled(&countdown_card(&countdown.display_text(now_ms), &countdown.style)?)
                        })
                    })
                    .map(LayerFrame::Raster)
                }
                SourceKind::Chat(style) => {
                    let Some((chat, pose)) = self.shown_chat() else {
                        // Ya se ha ido (o no había): sobra su tarjeta.
                        self.cache.borrow_mut().remove(&source.id);
                        continue;
                    };
                    let wrap = source.w.max(120.0);
                    let drawing = std::time::Instant::now();
                    let mut drawn = false;
                    let image = self.cached(source, ImageDetail::Chat(chat.clone(), wrap), |this| {
                        drawn = true;
                        text_context(|| this.rasterize_card_pooled(&chat_card(&chat, style, wrap)?))
                    });
                    // Lo que tarda en dibujarse no se descuenta de su entrada: no la empieza a saltos.
                    if drawn && let Some(since) = &mut self.chat_since {
                        *since += drawing.elapsed();
                    }
                    let Some(frame) = image else { continue };
                    let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
                    if iw < 1.0 || ih < 1.0 {
                        continue;
                    }
                    self.note_size(source.id, (iw, ih));
                    // Si no cabe en su rectángulo, se reduce.
                    let fit = (source.w / iw).min(source.h / ih).min(1.0);
                    // Sólo se desplaza: cambiar el tamaño del texto en cada fotograma lo hace temblar.
                    let opacity = source.opacity * pose.opacity;
                    // En horizontal va pegado al borde inferior izquierdo del rectángulo (crece
                    // hacia arriba); en vertical, centrado en él.
                    let vertical = self.canvas.1 > self.canvas.0;
                    let place = |w: f32, h: f32| {
                        if vertical {
                            (source.x + (source.w - w) / 2.0, source.y + (source.h - h) / 2.0)
                        } else {
                            (source.x, source.y + source.h - h)
                        }
                    };
                    let (w, h) = (iw * fit, ih * fit);
                    let (x, y) = place(w, h);
                    if self.chat.is_some() {
                        self.chat_rect = Some((x, y, w, h));
                    }
                    let y = y + pose.drop * (h * 0.4).clamp(16.0, 64.0);
                    // Sombra suave con la forma de la tarjeta, para que se lea sobre lo que tape.
                    let size = style.size.clamp(8.0, 400.0) * fit;
                    let radius = (size as f64 * CHAT_RADIUS) as f32;
                    let blur = (size * 0.6).clamp(6.0, 48.0);
                    layers.push(Layer {
                        content: LayerContent::Color(0),
                        x: x - blur * 1.5,
                        y: y - blur * 1.5 + blur * 0.45,
                        w: w + blur * 3.0,
                        h: h + blur * 3.0,
                        opacity,
                        region: FULL_REGION,
                        fx: LayerFx {
                            shape: Some(Shape { w, h, radius, border: 0.0, border_rgb: 0 }),
                            shadow: Some((blur, 0.45)),
                        },
                    });
                    layers.push(Layer {
                        content: LayerContent::Frame(LayerFrame::Raster(frame)),
                        x,
                        y,
                        w,
                        h,
                        opacity,
                        region: FULL_REGION,
                        fx: LayerFx::default(),
                    });
                    continue;
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => frame_for(index).map(LayerFrame::Live),
            };
            let Some(frame) = frame else { continue };
            let (iw, ih) = (frame.buffer().width() as f32, frame.buffer().height() as f32);
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            // Se guarda el tamaño sin recortar: es la referencia del recorte.
            self.note_size(source.id, (iw, ih));
            // "Contain": la parte visible nunca se deforma dentro de su rectángulo.
            let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
            let region = source.crop.uv((iw, ih));
            let effects = &source.effects;
            let radius = match effects.mask {
                Mask::None => 0.0,
                Mask::Rounded => effects.radius.max(0.0),
                Mask::Circle => 1.0e6,
            };
            let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
            // El círculo es de verdad un círculo, centrado en la imagen (no una cápsula).
            let (shape_w, shape_h) = if effects.mask == Mask::Circle { (w.min(h), w.min(h)) } else { (w, h) };
            let shape = Shape { w: shape_w, h: shape_h, radius, border, border_rgb: effects.border_rgb };
            if effects.shadow {
                let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
                let dy = blur * 0.45;
                // En un rectángulo ampliado para que quepa el desenfoque.
                let (sx, sy, sw, sh) = (x - blur * 1.5, y - blur * 1.5 + dy, w + blur * 3.0, h + blur * 3.0);
                layers.push(Layer {
                    content: LayerContent::Color(0),
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                    opacity: source.opacity,
                    region,
                    fx: LayerFx { shape: Some(shape), shadow: Some((blur, 0.5)) },
                });
            }
            let shaped = effects.mask != Mask::None || border > 0.0;
            layers.push(Layer {
                content: LayerContent::Frame(frame),
                x,
                y,
                w,
                h,
                opacity: source.opacity,
                region,
                fx: LayerFx { shape: shaped.then_some(shape), shadow: None },
            });
        }
        // Con la animación acabada, esto ya es su estado final.
        self.chat_settling &= self.chat_animating();
        self.alert.settling &= self.alert.animating(self.clock);
        layers
    }

    fn cached(
        &mut self,
        source: &Source,
        detail: ImageDetail,
        make: impl FnOnce(&mut Self) -> Option<PixelBuffer>,
    ) -> Option<std::rc::Rc<Raster>> {
        if let Some(entries) = self.cache.borrow_mut().get_mut(&source.id) {
            if let Some(hit) = entries.iter().find(|e| e.kind == source.kind && e.detail == detail) {
                return hit.raster.clone();
            }
            // Sólo el chat y las alertas tienen dos variantes simultáneas (ancho por lienzo).
            // Suelta el mensaje o el segundo de la cuenta atrás anterior antes de rasterizar el nuevo.
            entries.retain(|e| match (&e.detail, &detail) {
                (ImageDetail::Chat(old, _), ImageDetail::Chat(new, _)) => old == new && e.kind == source.kind,
                (ImageDetail::TwitchAlert(old, _), ImageDetail::TwitchAlert(new, _)) => {
                    old == new && e.kind == source.kind
                }
                _ => false,
            });
            if entries.len() == 2 {
                entries.remove(0);
            }
        }
        let raster = make(self).map(|buffer| std::rc::Rc::new(Raster { buffer, texture: Default::default() }));
        self.cache.borrow_mut().entry(source.id).or_default().push(CachedImage {
            kind: source.kind.clone(), detail, raster: raster.clone(), hidden_since: None, loading: None,
        });
        raster
    }

    /// Imagen de archivo. Decodificarla y rasterizarla tarda decenas de ms (una
    /// 4K, unos 70): se hace en otro hilo para que su primera aparición no se
    /// coma frames del directo. Mientras tanto no se dibuja (aparece unos
    /// frames después) y `waiting_for_images` pide seguir componiendo.
    fn file_image(&mut self, source: &Source, path: &str) -> Option<std::rc::Rc<Raster>> {
        let mut cache = self.cache.borrow_mut();
        let mut finished = false;
        let out = 'lookup: {
            let entries = cache.entry(source.id).or_default();
            if let Some(entry) = entries.iter_mut().find(|e| e.kind == source.kind && e.detail == ImageDetail::Static) {
                if let Some(loading) = &entry.loading {
                    match loading.try_recv() {
                        Ok(buffer) => {
                            entry.raster =
                                buffer.map(|buffer| std::rc::Rc::new(Raster { buffer, texture: Default::default() }));
                            finished = true;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break 'lookup None,
                        // No se pudo leer: como un archivo que no existe.
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => finished = true,
                    }
                    entry.loading = None;
                }
                break 'lookup entry.raster.clone();
            }
            // Otra imagen en esta fuente: la anterior ya no sirve.
            entries.clear();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            decode_image_async(path.to_string(), tx);
            entries.push(CachedImage {
                kind: source.kind.clone(),
                detail: ImageDetail::Static,
                raster: None,
                hidden_since: None,
                loading: Some(rx),
            });
            None
        };
        if finished {
            cache.loaded_seq = cache.loaded_seq.wrapping_add(1);
        }
        out
    }

    /// ¿Falta por llegar alguna imagen de archivo? Hasta entonces hay que
    /// volver a componer aunque no cambie nada más.
    pub fn waiting_for_images(&self) -> bool {
        self.cache.borrow().values().flatten().any(|e| e.loading.is_some())
    }

    /// ¿Llegó alguna imagen en segundo plano que este lienzo aún no ha compuesto?
    pub fn has_fresh_images(&self) -> bool {
        self.cache.borrow().loaded_seq != self.seen_loaded_seq
    }

    /// Pone en hora las animaciones del mensaje del chat: `tick` es el instante del fotograma.
    pub fn set_clock(&mut self, tick: std::time::Instant) {
        self.clock = tick;
    }

    /// Por dónde va la entrada del mensaje del chat.
    fn chat_entrance(&self) -> ChatPose {
        self.chat_since.map_or(ChatPose::RESTED, |since| ChatPose::entering(self.clock.saturating_duration_since(since)))
    }

    /// El mensaje del chat que toca pintar y dónde: el que se está yendo o, en
    /// cuanto deja el sitio, el actual.
    fn shown_chat(&self) -> Option<(std::sync::Arc<ChatHighlight>, ChatPose)> {
        if let Some((chat, since, from)) = &self.chat_leaving
            && let Some(pose) = from.leaving(self.clock.saturating_duration_since(*since))
        {
            return Some((chat.clone(), pose));
        }
        self.chat.as_ref().map(|chat| (chat.clone(), self.chat_entrance()))
    }

    /// El mensaje del chat o la alerta de Twitch siguen entrando o saliendo: hay
    /// que componer cada frame aunque no cambie nada más.
    pub fn animating(&self) -> bool {
        self.chat_animating() || self.alert.animating(self.clock)
    }

    fn chat_animating(&self) -> bool {
        match &self.chat {
            Some(_) => self.chat_since.is_some_and(|since| self.clock < since + CHAT_ENTRANCE),
            None => self.chat_leaving.as_ref().is_some_and(|(_, since, _)| self.clock < *since + CHAT_EXIT),
        }
    }

    /// Pone al día las fuentes «Chat» con los últimos mensajes. Devuelve si hay
    /// que volver a componer. Se llama en cada tick: sin novedades no hace nada.
    pub fn update_feeds(&mut self, messages: &std::sync::Arc<Vec<ChatMessage>>, live: bool) -> bool {
        let changed = live != self.feed_live || !std::sync::Arc::ptr_eq(messages, &self.feed_messages);
        if changed {
            self.feed_messages = messages.clone();
            self.feed_live = live;
        }
        let mut render = false;
        for feed in self.feeds.values_mut() {
            render |= feed.update(messages, live, changed);
        }
        render
    }

    /// Sigue pendiente de componer el estado final reposado (dentro o fuera del todo).
    pub fn needs_chat_settle(&self) -> bool {
        self.chat_settling || self.alert.settling
    }

    fn rasterize_card_pooled(&mut self, card: &Card) -> Option<PixelBuffer> {
        rasterize_card_with_pool(card, &mut self.card_pool)
    }
}

// ---------- Mensaje del chat ----------

/// Reparte `text` en líneas que no superan `max` según `measure`. Las palabras
/// más largas que una línea se parten por caracteres. Busca cada corte por
/// bisección: medir texto es lo que más cuesta, y un enlace o un mensaje de spam
/// de cientos de caracteres no puede costar una medida por carácter.
fn wrap_lines(text: &str, max: f64, mut measure: impl FnMut(&str) -> f64) -> Vec<String> {
    // El mayor `n` de `1..=len` con el que cabe `text(n)`; 0 si no cabe ninguno.
    let mut longest = |len: usize, text: &dyn Fn(usize) -> String| {
        let (mut lo, mut hi, mut mid) = (0, len, len);
        while lo < hi {
            if measure(&text(mid)) <= max { lo = mid } else { hi = mid - 1 }
            mid = (lo + hi).div_ceil(2);
        }
        lo
    };
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut words: std::collections::VecDeque<String> = paragraph.split_whitespace().map(String::from).collect();
        while !words.is_empty() {
            let line = |n: usize| words.range(..n).map(String::as_str).collect::<Vec<_>>().join(" ");
            let fit = longest(words.len(), &line);
            if fit > 0 {
                lines.push(line(fit));
                words.drain(..fit);
                continue;
            }
            // No cabe ni una palabra: lo que quepa de ella, y el resto sigue en la siguiente línea.
            let chars: Vec<char> = words.pop_front().unwrap_or_default().chars().collect();
            let fit = longest(chars.len(), &|n| chars[..n].iter().collect()).max(1);
            lines.push(chars.iter().take(fit).collect());
            if fit < chars.len() {
                words.push_front(chars[fit..].iter().collect());
            }
        }
    }
    lines
}

/// Lo que tarda en entrar el mensaje del chat.
const CHAT_ENTRANCE: std::time::Duration = std::time::Duration::from_millis(700);
/// Lo que tarda en irse.
const CHAT_EXIT: std::time::Duration = std::time::Duration::from_millis(300);

/// Dónde está el mensaje del chat mientras entra o sale.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ChatPose {
    /// Cuánto le falta por subir: de 1 (abajo del todo) a 0 (en su sitio).
    drop: f32,
    opacity: f32,
}

impl ChatPose {
    const RESTED: Self = Self { drop: 0.0, opacity: 1.0 };

    /// Sube como un muelle sin rebote (arranca y frena poco a poco) y aparece del
    /// todo en el primer tercio, para que se vea subir.
    fn entering(elapsed: std::time::Duration) -> Self {
        const STIFFNESS: f32 = 8.0;
        let t = elapsed.as_secs_f32() / CHAT_ENTRANCE.as_secs_f32();
        if t >= 1.0 {
            return Self::RESTED;
        }
        let spring = |t: f32| (1.0 + STIFFNESS * t) * (-STIFFNESS * t).exp();
        Self { drop: (spring(t) - spring(1.0)) / (1.0 - spring(1.0)), opacity: super::core::ease(t * 3.0) }
    }

    /// Baja y se desvanece desde donde estuviera; `None` cuando ya se ha ido.
    fn leaving(self, elapsed: std::time::Duration) -> Option<Self> {
        let t = elapsed.as_secs_f32() / CHAT_EXIT.as_secs_f32();
        (t < 1.0).then(|| Self { drop: self.drop + (1.0 - self.drop) * t * t, opacity: self.opacity * (1.0 - super::core::ease(t)) })
    }
}

/// Fondo de la tarjeta del chat (y color de la inicial del autor).
const CHAT_BACKGROUND: u32 = 0x101116;
/// Radio de la tarjeta del chat, en proporción al tamaño de letra.
const CHAT_RADIUS: f64 = 0.55;

#[cfg(test)]
mod chat_tests {
    use super::*;

    /// Capas de la tarjeta del chat: (sombra, tarjeta).
    fn chat_layers(comp: &mut Compositor, scene: &Scene) -> (Layer, Layer) {
        let mut layers = comp.compose(scene, |_| None).into_iter();
        (layers.next().expect("sombra"), layers.next().expect("tarjeta"))
    }

    #[test]
    fn chat_enters_animated_and_centers_on_vertical() {
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        comp.set_canvas(1920, 1080);
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new("Chat", SourceKind::Chat(Default::default()), (1920, 1080)));
        let keep = HashMap::from([(scene.sources[0].id, true)]);
        let chat = ChatHighlight { name: "midu".into(), color: 0xFFD600, text: "Hola".into(), ..Default::default() };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(chat.clone())));
        assert!(comp.animating());
        let (_, entering) = chat_layers(&mut comp, &scene);
        assert!(entering.opacity < 0.5, "empieza casi transparente: {}", entering.opacity);
        // Ya ha entrado: en su sitio, pegada abajo a la izquierda.
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        assert!(!comp.animating());
        let (shadow, card) = chat_layers(&mut comp, &scene);
        let source = &scene.sources[0];
        assert_eq!((card.opacity, shadow.opacity), (1.0, 1.0));
        assert_eq!((card.x, card.y + card.h), (source.x, source.y + source.h));
        assert!(entering.y > card.y && entering.w == card.w, "sólo sube al entrar");
        // El mismo mensaje no vuelve a animarse; otro sí.
        comp.retain_sources(&keep, Some(std::sync::Arc::new(chat.clone())));
        assert!(!comp.animating());
        // Ni cuando llega su avatar.
        let with_avatar = ChatHighlight { avatar: Some([0u8; 4].into()), ..chat.clone() };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(with_avatar)));
        assert!(!comp.animating());
        let other = ChatHighlight { key: 1, text: "Otro".into(), ..chat };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(other)));
        assert!(comp.animating());
        // Antes de que entre, el anterior se va desde donde estaba.
        let (_, replaced) = chat_layers(&mut comp, &scene);
        assert_eq!((replaced.y, replaced.opacity), (card.y, 1.0));
        comp.clock += CHAT_EXIT;
        assert_eq!(chat_layers(&mut comp, &scene).1.opacity, 0.0);
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        let (_, card) = chat_layers(&mut comp, &scene);
        assert!(card.opacity == 1.0 && !comp.animating() && !comp.needs_chat_settle());
        // Al quitarlo, se va con la animación al revés y deja de pintarse.
        comp.retain_sources(&keep, None);
        chat_layers(&mut comp, &scene);
        assert!(comp.animating() && comp.needs_chat_settle());
        comp.clock += CHAT_EXIT / 2;
        let (_, leaving) = chat_layers(&mut comp, &scene);
        assert!(leaving.opacity > 0.3 && leaving.opacity < 0.8 && leaving.y > card.y, "a medio salir: {}", leaving.opacity);
        comp.clock += CHAT_EXIT;
        assert!(!comp.animating() && comp.needs_chat_settle(), "falta componer el fotograma sin él");
        assert!(comp.compose(&scene, |_| None).is_empty() && !comp.needs_chat_settle());
        comp.retain_sources(&keep, Some(std::sync::Arc::new(ChatHighlight { text: "Otro".into(), ..Default::default() })));
        // En vertical va centrada en su caja.
        comp.set_canvas(1080, 1920);
        comp.chat_since = None;
        scene.sources[0] = Source { id: scene.sources[0].id, ..Source::new("Chat", SourceKind::Chat(Default::default()), (1080, 1920)) };
        let (_, card) = chat_layers(&mut comp, &scene);
        let source = &scene.sources[0];
        assert!(((card.x + card.w / 2.0) - (source.x + source.w / 2.0)).abs() < 0.5);
        assert!(((card.y + card.h / 2.0) - (source.y + source.h / 2.0)).abs() < 0.5);
    }

    /// A 30 fps ningún fotograma da un salto, ni al arrancar ni al frenar.
    #[test]
    fn chat_moves_in_small_steps() {
        let frame = std::time::Duration::from_secs(1) / 30;
        let poses: Vec<_> = (0..=22).map(|i| ChatPose::entering(frame * i)).collect();
        assert_eq!((poses[0], poses[22]), (ChatPose { drop: 1.0, opacity: 0.0 }, ChatPose::RESTED));
        let steps: Vec<_> = poses.windows(2).map(|p| p[0].drop - p[1].drop).collect();
        assert!(steps.iter().all(|step| (0.0..0.15).contains(step)), "{steps:?}");
        assert!(steps.windows(2).all(|s| (s[0] - s[1]).abs() < 0.07), "{steps:?}");
    }

    #[test]
    fn wraps_words_and_long_words() {
        let measure = |t: &str| t.chars().count() as f64 * 10.0;
        assert_eq!(wrap_lines("hola que tal estas", 90.0, measure), ["hola que", "tal estas"]);
        assert_eq!(wrap_lines("abcdefghijkl", 50.0, measure), ["abcde", "fghij", "kl"]);
        assert_eq!(wrap_lines("uno\ndos", 500.0, measure), ["uno", "dos"]);
        assert!(wrap_lines("   ", 50.0, measure).is_empty());
    }

    #[test]
    fn chat_card_wraps_to_width() {
        let style = ChatOverlayStyle::default();
        let short = ChatHighlight { name: "midudev".into(), color: 0xFF4500, text: "Hola".into(), ..Default::default() };
        let long = ChatHighlight { text: "Este es un mensaje bastante largo que tiene que ocupar varias líneas en la tarjeta".into(), ..short.clone() };
        let (sw, sh) = chat_size(&short, &style, 600.0).unwrap();
        let (lw, lh) = chat_size(&long, &style, 600.0).unwrap();
        assert!(sw < 600.0 && lw <= 600.0, "{sw} {lw}");
        assert!(lh > sh * 1.5, "el mensaje largo ocupa varias líneas: {sh} → {lh}");
    }

    /// `ESCENARIA_CHAT_PNG=/ruta.png cargo test -- --ignored chat_card_png`: guarda la tarjeta para verla.
    #[test]
    #[ignore]
    fn chat_card_png() {
        let path = std::env::var("ESCENARIA_CHAT_PNG").expect("ESCENARIA_CHAT_PNG");
        // Con `ESCENARIA_CHAT_IMAGE=/ruta.png`, esa imagen hace de avatar y de emoji.
        let image: Option<std::sync::Arc<[u8]>> =
            std::env::var("ESCENARIA_CHAT_IMAGE").ok().map(|path| std::fs::read(path).unwrap().into());
        let text = "¿Alguien ha probado :a: ya el nuevo modo de Escenaria para enseñar mensajes del chat en el directo? 🚀 :a::a:";
        let chat = ChatHighlight {
            name: "midudev".into(),
            color: 0x9146FF,
            text: text.into(),
            avatar: image.clone(),
            emotes: image.iter().flat_map(|i| text.match_indices(":a:").map(|(at, _)| (at..at + 3, i.clone()))).collect(),
            ..Default::default()
        };
        let card = chat_card(&chat, &ChatOverlayStyle::default(), 640.0).unwrap();
        let buffer = rasterize_card_with_pool(&card, &mut None).unwrap();
        platform::ci::write_png(&buffer, &path).unwrap();
    }
}

#[cfg(test)]
mod countdown_tests {
    use super::*;

    #[core::prelude::v1::test]
    fn countdown_box_follows_font_size_and_background() {
        let mut countdown = Countdown::default();
        let (w, h) = countdown_size(&countdown).expect("medida");
        assert!(w > h && h > countdown.style.size, "caja {w}×{h}");
        countdown.style.size *= 2.0;
        let (w2, _) = countdown_size(&countdown).unwrap();
        assert!(w2 > w * 1.5, "al duplicar la letra la caja crece ({w} → {w2})");
        countdown.style.background = false;
        let (w3, h3) = countdown_size(&countdown).unwrap();
        assert!(w3 < w2 && h3 < h * 2.0);
        for font in CountdownFont::ALL {
            countdown.style.font = font;
            assert!(countdown_size(&countdown).is_some(), "{font:?}");
        }
    }

    #[core::prelude::v1::test]
    fn countdown_digits_have_fixed_width() {
        // Georgia (Serif) no trae cifras de ancho fijo: ahí la caja sí cambia.
        for font in CountdownFont::ALL.into_iter().filter(|font| *font != CountdownFont::Serif) {
            let mut countdown = Countdown::default();
            countdown.style.font = font;
            countdown.duration_secs = 11 * 60 + 11;
            let ones = countdown_size(&countdown).unwrap();
            countdown.duration_secs = 8 * 60 + 8;
            let eights = countdown_size(&countdown).unwrap();
            assert!((ones.0 - eights.0).abs() <= 1.0, "{font:?}: {ones:?} vs {eights:?}");
        }
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    /// Compositor cuya salida se queda en la CPU, para poder leerla.
    fn readable_compositor() -> Compositor {
        let mut comp = Compositor::new(GpuResources::prepare().expect("GPU"));
        comp.gpu.shared_output = false;
        comp
    }

    /// Bytes de todos los planos: NV12 (programa) o BGRA (preview).
    fn pixels(frame: &PixelBuffer) -> Vec<u8> {
        let (planes, row_bytes) = if frame.is_planar() { (2, frame.width()) } else { (1, frame.width() * 4) };
        let lock = frame.lock_read().expect("bloqueo");
        let mut bytes = Vec::new();
        for index in 0..planes {
            let plane = lock.plane(index).expect("plano");
            for row in 0..plane.height {
                bytes.extend_from_slice(plane.row(row, row_bytes));
            }
        }
        bytes
    }

    /// Líneas de 1 px reducidas a la mitad (una pantalla 4K en un lienzo 1080p):
    /// deben dar un gris uniforme, sin bandas de moiré. Con reducciones mayores el
    /// filtro de Direct3D no llega y sí aparecen (ver `compositor/d3d11.rs`).
    #[test]
    fn halving_does_not_alias_fine_lines() {
        use super::super::sys::{BufferPool, ColorMatrix};
        let (sw, sh) = (3840usize, 64usize);
        let pool = BufferPool::new(sw as u32, sh as u32, platform::cv::format::BGRA, ColorMatrix::Bt709).unwrap();
        let mut buffer = pool.next_mut().unwrap();
        {
            let mut lock = buffer.lock().unwrap();
            let plane = lock.plane_mut(0).unwrap();
            for y in 0..sh {
                for x in 0..sw {
                    let v = if x % 2 == 0 { 255 } else { 0 };
                    plane.data[y * plane.stride + x * 4..][..4].copy_from_slice(&[v, v, v, 255]);
                }
            }
        }
        let lines = buffer.into_shared();
        let factor = 2usize;
        let (w, h) = (sw / factor, 16);
        let mut comp = readable_compositor();
        comp.set_canvas(w as u32, h as u32);
        let mut scene = Scene::new("Líneas");
        let mut source = Source::new("Pantalla", SourceKind::Display { display_id: 1, show_cursor: false, uuid: None }, (w as u32, h as u32));
        source.set_rect((0.0, 0.0, w as f32, sh as f32 / factor as f32));
        scene.sources.push(source);
        let layers = comp.compose(&scene, |_| Some(lines.clone()));
        let out = comp.render(&layers, Target::Program).unwrap();
        let luma = pixels(&out);
        let row = &luma[(sh / factor / 2) * w..][..w];
        // Lejos de los bordes (el recorte repite el texel del borde).
        let inner = &row[8..w - 8];
        let (lo, hi) = (*inner.iter().min().unwrap(), *inner.iter().max().unwrap());
        assert!(hi - lo <= 6, "{factor}×: luma entre {lo} y {hi}");
    }

    #[test]
    fn opaque_clear_matches_the_drawn_background() {
        let mut comp = readable_compositor();
        comp.set_canvas(32, 32);
        let mut scene = Scene::new("Fondo");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0 }, (32, 32)));
        for rgb in [0, 0xffffff, 0x808080, 0xff0000, 0x00ff00, 0x0000ff, 0x1e3a8a, 0x166534] {
            scene.sources[0].kind = SourceKind::Color { rgb };
            let mut layers = comp.compose(&scene, |_| None);
            for target in [Target::Program, Target::Preview(32, 32)] {
                layers[0].w = 32.0;
                let clear = pixels(&comp.render(&layers, target).unwrap());
                layers[0].w = 30.0;
                let draw = pixels(&comp.render(&layers, target).unwrap());
                // Una fila de cada plano: 32 bytes en NV12, 128 en BGRA. El borde derecho no cuenta.
                let row = if target == Target::Program { 32 } else { 128 };
                for (a, b) in clear.chunks_exact(row).zip(draw.chunks_exact(row)) {
                    let inner = row * 28 / 32;
                    assert_eq!(&a[..inner], &b[..inner], "{rgb:06x} {target:?}");
                }
            }
        }
    }

    #[test]
    fn batched_transitions_match_separate_submissions() {
        let mut comp = readable_compositor();
        comp.set_canvas(96, 64);
        let mut scene = Scene::new("Fundido");
        scene.sources.push(Source::new("Base", SourceKind::Color { rgb: 0x406020 }, (96, 64)));
        let first = comp.compose(&scene, |_| None);
        scene.sources[0].kind = SourceKind::Color { rgb: 0x3070ff };
        scene.sources[0].set_rect((11.0, 9.0, 51.0, 40.0));
        let second = comp.compose(&scene, |_| None);
        for target in [Target::Program, Target::Preview(64, 40)] {
            let preview = (target == Target::Program).then_some((30, 22));
            for second in [None, Some(second.as_slice())] {
                let opacity = 0.37;
                // Las dos escenas se renderizan como programa, también para el preview.
                let buffer = comp.render(&first, Target::Program).unwrap();
                let mut layers = vec![comp.full_layer(buffer, if second.is_some() { 1.0 } else { opacity })];
                if let Some(second) = second {
                    let buffer = comp.render(second, Target::Program).unwrap();
                    layers.push(comp.full_layer(buffer, opacity));
                }
                let (expected, scaled) = comp.render_frame(&layers, target, preview).unwrap();
                let pending = comp.submit_transition(&first, second, opacity, target, preview).unwrap();
                let (actual, actual_scaled) = comp.complete_render(pending).unwrap();
                assert!(pixels(&actual) == pixels(&expected), "target {target:?}, crossfade {}", second.is_some());
                assert_eq!(actual_scaled.as_ref().map(pixels), scaled.as_ref().map(pixels));
            }
        }
    }

    #[test]
    fn program_and_scaled_preview_match_separate_passes() {
        let mut comp = readable_compositor();
        let size = (192, 108);
        comp.set_canvas(size.0, size.1);
        let mut scene = Scene::new("Preview");
        for (i, rgb) in [0xff0000, 0x00ff00, 0x0000ff, 0x7f91a3, 0xffffff].into_iter().enumerate() {
            let mut source = Source::new("Banda", SourceKind::Color { rgb }, size);
            source.set_rect((i as f32 * 35.0, i as f32 * 3.0, 44.0, 89.0));
            scene.sources.push(source);
        }
        let layers = comp.compose(&scene, |_| None);
        let reference = comp.render(&layers, Target::Program).unwrap();
        for size in [(192, 108), (98, 62), (227, 151), (1, 1)] {
            let (program, preview) = comp.render_frame(&layers, Target::Program, Some(size)).unwrap();
            assert_eq!(pixels(&program), pixels(&reference));
            let preview = preview.expect("preview en el mismo envío a la GPU");
            let expected = comp.render_preview_from_output(&reference, size.0, size.1).unwrap();
            assert_eq!((preview.width(), preview.height()), (expected.width(), expected.height()));
            assert_eq!(pixels(&preview), pixels(&expected), "preview {size:?}");
        }
    }
}

#[cfg(test)]
mod image_cache_tests {
    use super::*;
    use crate::config::{Scene, Source};

    fn frame_of(comp: &mut Compositor, scene: &Scene) -> PixelBuffer {
        let layers = comp.compose(scene, |_| None);
        // La primera capa con imagen (la tarjeta del chat lleva antes su sombra).
        let frame = layers.into_iter().find_map(|l| match l.content {
            LayerContent::Frame(frame) => Some(frame),
            _ => None,
        });
        frame.expect("sin imagen").buffer().clone()
    }

    #[test]
    fn clearing_a_highlight_releases_both_wrapped_cards() {
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new("Chat", SourceKind::Chat(Default::default()), (400, 300)));
        let id = scene.sources[0].id;
        let keep = HashMap::from([(id, true)]);
        let chat = ChatHighlight { name: "Midu".into(), color: 0xffffff, text: "Un mensaje de prueba".into(), ..Default::default() };
        comp.retain_sources(&keep, Some(std::sync::Arc::new(chat)));
        scene.sources[0].w = 400.0;
        let wide = frame_of(&mut comp, &scene);
        scene.sources[0].w = 180.0;
        assert_ne!(frame_of(&mut comp, &scene), wide);
        scene.sources[0].w = 400.0;
        assert_eq!(frame_of(&mut comp, &scene), wide);
        comp.retain_sources(&keep, None);
        comp.clock += CHAT_EXIT;
        assert!(comp.compose(&scene, |_| None).is_empty());
        assert!(!comp.cache.borrow().contains_key(&id), "al acabar de salir suelta sus tarjetas");
    }

    #[test]
    fn raster_texture_is_shared_and_released_on_idle() {
        let gpu = GpuResources::prepare().unwrap();
        let (mut main, mut vertical) = (Compositor::new(gpu.clone()), Compositor::new(gpu));
        vertical.share_images(&main);
        let mut scene = Scene::new("Prueba");
        scene.sources.push(Source::new("Texto", SourceKind::Text { text: "GPU".into(), size: 24., rgb: 0xffffff }, (128, 64)));
        let id = scene.sources[0].id;
        let mut texture: Option<Texture> = None;
        for comp in [&mut main, &mut vertical] {
            comp.set_canvas(128, 64);
            let layers = comp.compose(&scene, |_| None);
            comp.render(&layers, Target::Program).unwrap();
            let cache = comp.cache.borrow();
            let raster = cache[&id][0].raster.as_ref().unwrap();
            let current = raster.texture.get().unwrap();
            if let Some(previous) = &texture {
                assert!(current.is_same(previous));
            }
            texture = Some(current.clone());
        }
        let weak = std::rc::Rc::downgrade(main.cache.borrow()[&id][0].raster.as_ref().unwrap());
        drop(texture);
        main.retain_sources(&HashMap::from([(id, false)]), None);
        // Oculta se conserva (volver a mostrarla es inmediato) hasta que falte sitio.
        assert!(weak.upgrade().is_some());
        evict_hidden(&mut main.cache.borrow_mut(), 0);
        assert!(weak.upgrade().is_none());
        assert!(main.native_sizes.contains_key(&id));
        frame_of(&mut main, &scene);
        main.clear_images();
        assert!(vertical.cache.borrow().is_empty());
    }

    /// Los dos lienzos comparten las imágenes rasterizadas; al cambiar la fuente
    /// se rehace y la versión anterior se suelta.
    #[test]
    fn canvases_share_rasterized_images() {
        let gpu = GpuResources::prepare().expect("GPU");
        let (mut main, mut vertical) = (Compositor::new(gpu.clone()), Compositor::new(gpu));
        vertical.share_images(&main);
        let mut scene = Scene::new("Prueba");
        let text = SourceKind::Text { text: "Hola".into(), size: 48.0, rgb: 0xFFFFFF };
        scene.sources.push(Source::new("Texto", text, (1920, 1080)));
        let first = frame_of(&mut main, &scene);
        assert_eq!(frame_of(&mut vertical, &scene), first, "el vertical reutiliza la imagen");
        assert_eq!(frame_of(&mut main, &scene), first);

        scene.sources[0].kind = SourceKind::Text { text: "Adiós".into(), size: 48.0, rgb: 0xFFFFFF };
        let second = frame_of(&mut vertical, &scene);
        assert_ne!(second, first);
        assert_eq!(frame_of(&mut main, &scene), second);
        let id = scene.sources[0].id;
        assert_eq!(main.cache.borrow()[&id].len(), 1, "no se queda la imagen del texto anterior");
    }

    #[test]
    fn images_of_another_scene_stay_rasterized_within_a_budget() {
        let gpu = GpuResources::prepare().expect("GPU");
        let mut comp = Compositor::new(gpu);
        let mut scene = Scene::new("Prueba");
        for text in ["Uno", "Dos"] {
            let kind = SourceKind::Text { text: text.into(), size: 48.0, rgb: 0xFFFFFF };
            scene.sources.push(Source::new(text, kind, (1920, 1080)));
        }
        frame_of(&mut comp, &scene);
        let (first, second) = (scene.sources[0].id, scene.sources[1].id);
        let raster = |comp: &Compositor, id| comp.cache.borrow()[&id][0].raster.clone().unwrap();
        let before = raster(&comp, first);
        // Se cambia a una escena sin ellas: siguen rasterizadas…
        comp.retain_sources(&HashMap::from([(first, false)]), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        comp.retain_sources(&HashMap::new(), None);
        assert_eq!(comp.cache.borrow().len(), 2);
        // …y al volver se usa la misma imagen, sin rasterizarla otra vez.
        comp.retain_sources(&HashMap::from([(first, true), (second, true)]), None);
        frame_of(&mut comp, &scene);
        assert!(std::rc::Rc::ptr_eq(&before, &raster(&comp, first)));
        assert!(comp.cache.borrow()[&first][0].hidden_since.is_none());
        // Sin sitio para las dos ocultas, se suelta la que lleva más tiempo oculta.
        comp.retain_sources(&HashMap::from([(second, true)]), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        comp.retain_sources(&HashMap::new(), None);
        let one = { let r = raster(&comp, second); r.buffer.width() as u64 * r.buffer.height() as u64 * 4 };
        evict_hidden(&mut comp.cache.borrow_mut(), one);
        let cache = comp.cache.borrow();
        assert!(!cache.contains_key(&first) && cache.contains_key(&second));
    }

    #[test]
    fn file_images_load_off_the_compositor_thread() {
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("logo.png");
        let card = rasterize_card_with_pool(&text_card("Logo", 64.0, 0xFFFFFF).unwrap(), &mut None).unwrap();
        platform::ci::write_png(&card, png.to_str().unwrap()).unwrap();
        let mut scene = Scene::new("Prueba");
        let kind = SourceKind::Image { path: png.to_string_lossy().into() };
        scene.sources.push(Source::new("Logo", kind, (1920, 1080)));
        let wait = |comp: &mut Compositor, scene: &Scene| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut layers = comp.compose(scene, |_| None);
            while comp.waiting_for_images() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
                layers = comp.compose(scene, |_| None);
            }
            layers
        };
        assert!(comp.compose(&scene, |_| None).is_empty(), "no espera a la imagen");
        assert!(comp.waiting_for_images(), "pide seguir componiendo hasta que llegue");
        assert_eq!(wait(&mut comp, &scene).len(), 1);
        assert!(!comp.waiting_for_images());
        // Un archivo que no existe no deja la composición esperando.
        scene.sources[0].kind = SourceKind::Image { path: dir.path().join("no.png").to_string_lossy().into() };
        assert!(wait(&mut comp, &scene).is_empty());
        assert!(!comp.waiting_for_images());
    }

    /// Lo que cuesta en el hilo de composición la primera aparición de una
    /// imagen y las siguientes. `ESCENARIA_BENCH_IMAGES=a.png,b.png`.
    #[test]
    #[ignore = "medición de rendimiento"]
    fn image_first_appearance_cost() {
        let paths = std::env::var("ESCENARIA_BENCH_IMAGES").unwrap_or_default();
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        for path in paths.split(',').filter(|p| !p.is_empty()) {
            let mut scene = Scene::new("Bench");
            scene.sources.push(Source::new("Imagen", SourceKind::Image { path: path.into() }, (1920, 1080)));
            let start = std::time::Instant::now();
            assert!(comp.compose(&scene, |_| None).is_empty());
            let composing = start.elapsed();
            while comp.compose(&scene, |_| None).is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let ready = start.elapsed();
            let start = std::time::Instant::now();
            frame_of(&mut comp, &scene);
            println!(
                "{path}: lista en {:.1} ms (en otro hilo), primera composición {:.3} ms, siguientes {:.3} ms",
                ready.as_secs_f64() * 1e3, composing.as_secs_f64() * 1e3, start.elapsed().as_secs_f64() * 1e3,
            );
        }
    }
}
