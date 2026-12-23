//! Dibujo 2D en la CPU para las tarjetas del compositor: texto con DirectWrite,
//! formas e imágenes con Direct2D sobre un bitmap de WIC, y decodificación de
//! imágenes con WIC. Todo en BGRA premultiplicado, como las fuentes de vídeo.
//!
//! Las fábricas se crean una vez por hilo (COM incluido) y los objetos que
//! devuelven no salen de él: ni `Text` ni `Canvas` son `Send`.

use super::com::Com;
use super::wide;
use std::cell::OnceCell;
use std::sync::Arc;
use windows::Win32::Foundation::{E_FAIL, GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES,
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory,
    ID2D1RenderTarget,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapSource, IWICImagingFactory,
    WICBitmapCacheOnDemand, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::PCWSTR;
use windows_numerics::{Matrix3x2, Vector2};

/// Lado máximo de un lienzo o una imagen decodificada.
const MAX_SIDE: u32 = 16384;

/// Familia de la fuente. Windows no trae una redondeada: usa la del sistema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    System,
    Mono,
    Rounded,
    Serif,
}

impl Family {
    fn name(self) -> &'static str {
        match self {
            Self::System | Self::Rounded => "Segoe UI",
            Self::Mono => "Consolas",
            Self::Serif => "Georgia",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    Regular,
    Medium,
    Semibold,
    Bold,
    Black,
}

impl Weight {
    fn dwrite(self) -> DWRITE_FONT_WEIGHT {
        DWRITE_FONT_WEIGHT(match self {
            Self::Regular => 400,
            Self::Medium => 500,
            Self::Semibold => 600,
            Self::Bold => 700,
            Self::Black => 900,
        })
    }
}

/// Descripción de una fuente: se resuelve al crear cada texto.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub family: Family,
    /// En píxeles.
    pub size: f64,
    pub weight: Weight,
    /// Cifras de ancho fijo (cuentas atrás).
    pub tabular: bool,
}

/// Fábricas de este hilo. Se sueltan antes que COM (orden de los campos).
struct Factories {
    dwrite: IDWriteFactory,
    d2d: ID2D1Factory,
    wic: IWICImagingFactory,
    _com: Com,
}

thread_local! {
    static FACTORIES: OnceCell<Option<Factories>> = const { OnceCell::new() };
}

fn create_factories() -> Option<Factories> {
    let com = Com::init();
    // SAFETY: llamadas de creación sin punteros de entrada; COM está iniciado en este hilo.
    let created = unsafe {
        let dwrite = DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED);
        let d2d = D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None);
        let wic = CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER);
        (dwrite, d2d, wic)
    };
    match created {
        (Ok(dwrite), Ok(d2d), Ok(wic)) => Some(Factories { dwrite, d2d, wic, _com: com }),
        (dwrite, d2d, wic) => {
            let error = dwrite.err().or(d2d.err()).or(wic.err());
            log::warn!("Dibujo 2D no disponible: {error:?}");
            None
        }
    }
}

fn with_factories<T>(work: impl FnOnce(&Factories) -> Option<T>) -> Option<T> {
    FACTORIES.with(|cell| cell.get_or_init(create_factories).as_ref().and_then(work))
}

/// Un texto en una línea, ya maquetado y medido.
pub struct Text {
    layout: IDWriteTextLayout,
    rgb: u32,
    pub width: f64,
    pub height: f64,
}

impl Text {
    /// `None` si está vacío o no se puede maquetar.
    pub fn new(text: &str, font: &Font, rgb: u32) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let family = wide(font.family.name());
        let locale = wide("");
        with_factories(|f| {
            // SAFETY: las cadenas viven durante la llamada y terminan en NUL;
            // `utf16` se pasa como slice con su longitud.
            unsafe {
                let format = f
                    .dwrite
                    .CreateTextFormat(
                        PCWSTR(family.as_ptr()),
                        None,
                        font.weight.dwrite(),
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        font.size.clamp(1.0, 4000.0) as f32,
                        PCWSTR(locale.as_ptr()),
                    )
                    .ok()?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()?;
                let layout = f.dwrite.CreateTextLayout(&utf16, &format, f32::MAX, f32::MAX).ok()?;
                if font.tabular {
                    let typography = f.dwrite.CreateTypography().ok()?;
                    let feature = DWRITE_FONT_FEATURE { nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, parameter: 1 };
                    typography.AddFontFeature(feature).ok()?;
                    let range = DWRITE_TEXT_RANGE { startPosition: 0, length: utf16.len() as u32 };
                    layout.SetTypography(&typography, range).ok()?;
                }
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics).ok()?;
                Some(Self {
                    layout,
                    rgb,
                    width: f64::from(metrics.widthIncludingTrailingWhitespace),
                    height: f64::from(metrics.height),
                })
            }
        })
    }
}

/// Imagen decodificada en BGRA premultiplicado, sin relleno entre filas.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pixels: Arc<[u8]>,
}

impl Image {
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}

/// Decodifica una imagen en memoria (PNG, JPEG, GIF, BMP, WebP si hay códec…).
pub fn decode(bytes: &[u8]) -> Option<Image> {
    if bytes.is_empty() {
        return None;
    }
    with_factories(|f| {
        // SAFETY: `bytes` sobrevive a la decodificación (se copia al final con `CopyPixels`).
        unsafe {
            let stream = f.wic.CreateStream().ok()?;
            stream.InitializeFromMemory(bytes).ok()?;
            let decoder = f.wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
            read_frame(&f.wic, &decoder.GetFrame(0).ok()?.into())
        }
    })
}

/// Decodifica un archivo de imagen.
pub fn decode_file(path: &str) -> Option<Image> {
    let path = wide(path);
    with_factories(|f| {
        // SAFETY: `path` termina en NUL y vive durante la llamada.
        unsafe {
            let decoder = f
                .wic
                .CreateDecoderFromFilename(PCWSTR(path.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .ok()?;
            read_frame(&f.wic, &decoder.GetFrame(0).ok()?.into())
        }
    })
}

/// Tamaño de un archivo de imagen, sin decodificar sus píxeles.
pub fn image_size(path: &str) -> Option<(u32, u32)> {
    let path = wide(path);
    with_factories(|f| {
        // SAFETY: `path` termina en NUL y vive durante la llamada; los punteros de salida son locales.
        unsafe {
            let decoder = f
                .wic
                .CreateDecoderFromFilename(PCWSTR(path.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .ok()?;
            let (mut w, mut h) = (0, 0);
            decoder.GetFrame(0).ok()?.GetSize(&mut w, &mut h).ok()?;
            (w > 0 && h > 0).then_some((w, h))
        }
    })
}

/// Guarda píxeles BGRA sin premultiplicar (filas de `width` × 4 bytes) como PNG.
pub fn encode_png(width: u32, height: u32, pixels: &[u8], path: &str) -> Result<(), String> {
    let stride = width.checked_mul(4).ok_or("ancho no válido")?;
    if width == 0 || height == 0 || pixels.len() != stride as usize * height as usize {
        return Err(format!("tamaño no válido: {width}×{height} con {} bytes", pixels.len()));
    }
    let path = wide(path);
    let wic = with_factories(|f| Some(f.wic.clone())).ok_or("WIC no disponible")?;
    // SAFETY: `path` termina en NUL y `pixels` cubre `stride` × `height` bytes;
    // todos los objetos WIC son de este hilo y se sueltan al volver.
    let written = unsafe {
        (|| -> windows::core::Result<()> {
            let stream = wic.CreateStream()?;
            stream.InitializeFromFilename(PCWSTR(path.as_ptr()), GENERIC_WRITE.0)?;
            let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            frame.Initialize(None)?;
            frame.SetSize(width, height)?;
            let mut format = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut format)?;
            // El códec PNG acepta BGRA tal cual; si pidiera otro formato habría que convertir.
            if format != GUID_WICPixelFormat32bppBGRA {
                return Err(E_FAIL.into());
            }
            frame.WritePixels(height, stride, pixels)?;
            frame.Commit()?;
            encoder.Commit()
        })()
    };
    written.map_err(|e| e.message())
}

/// Convierte el primer frame a BGRA premultiplicado y copia sus píxeles.
///
/// SAFETY: `source` debe ser un objeto WIC válido de este hilo.
unsafe fn read_frame(wic: &IWICImagingFactory, source: &IWICBitmapSource) -> Option<Image> {
    // SAFETY: ver el requisito de la función; el búfer tiene `stride` × alto bytes.
    unsafe {
        let converter = wic.CreateFormatConverter().ok()?;
        converter
            .Initialize(source, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
            .ok()?;
        let (mut width, mut height) = (0, 0);
        converter.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        let stride = width * 4;
        let mut pixels = vec![0u8; (stride * height) as usize];
        converter.CopyPixels(std::ptr::null(), stride, &mut pixels).ok()?;
        Some(Image { width, height, pixels: pixels.into() })
    }
}

/// Lienzo BGRA premultiplicado transparente. Coordenadas en píxeles con el
/// origen arriba a la izquierda.
pub struct Canvas {
    bitmap: IWICBitmap,
    target: ID2D1RenderTarget,
    factory: ID2D1Factory,
    width: u32,
    height: u32,
}

/// Imagen ya pintada: BGRA premultiplicado, filas de `width` × 4 bytes.
pub struct Bitmap {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Bitmap {
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Los píxeles de la fila `y`, contando desde arriba.
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        self.data.chunks_exact(self.width * 4).nth(y)
    }

    /// Pone debajo una sombra negra de opacidad `alpha`, desenfocada `blur`
    /// píxeles y bajada `offset_y`.
    pub fn add_drop_shadow(&mut self, blur: f64, offset_y: f64, alpha: f64) {
        if self.width == 0 || self.height == 0 || alpha <= 0.0 {
            return;
        }
        let mut shade = shifted_alpha(&self.data, self.width, self.height, offset_y.round() as isize);
        // Sigma = la mitad del radio de desenfoque.
        gaussian_blur(&mut shade, self.width, self.height, blur / 2.0);
        let alpha = alpha.clamp(0.0, 1.0) as f32;
        // Negro premultiplicado debajo: el color no cambia, sólo crece el alfa.
        for (pixel, shade) in self.data.as_chunks_mut::<4>().0.iter_mut().zip(shade) {
            let top = f32::from(pixel[3]) / 255.0;
            let below = shade * alpha * (1.0 - top);
            pixel[3] = ((top + below) * 255.0).round().min(255.0) as u8;
        }
    }
}

/// El alfa (0–1) de cada píxel, bajado `dy` filas (sube si es negativo).
fn shifted_alpha(data: &[u8], width: usize, height: usize, dy: isize) -> Vec<f32> {
    let mut alpha = vec![0.0f32; width * height];
    for y in 0..height {
        let Some(source) = y.checked_add_signed(-dy).filter(|&s| s < height) else { continue };
        let row = &data[source * width * 4..(source + 1) * width * 4];
        for (out, pixel) in alpha[y * width..(y + 1) * width].iter_mut().zip(row.as_chunks::<4>().0) {
            *out = f32::from(pixel[3]) / 255.0;
        }
    }
    alpha
}

/// Tres pasadas de caja por eje: se parece a un gaussiano de `sigma`.
fn gaussian_blur(values: &mut [f32], width: usize, height: usize, sigma: f64) {
    const PASSES: f64 = 3.0;
    let box_width = (12.0 * sigma * sigma / PASSES + 1.0).sqrt();
    let radius = ((box_width - 1.0) / 2.0).round() as usize;
    if radius == 0 {
        return;
    }
    let mut line = Vec::new();
    for _ in 0..PASSES as usize {
        for y in 0..height {
            box_blur_line(values, y * width, 1, width, radius, &mut line);
        }
        for x in 0..width {
            box_blur_line(values, x, width, height, radius, &mut line);
        }
    }
}

/// Media móvil de `2 × radius + 1` sobre `len` valores separados `step`; fuera, cero.
fn box_blur_line(values: &mut [f32], start: usize, step: usize, len: usize, radius: usize, line: &mut Vec<f32>) {
    line.clear();
    line.extend((0..len).map(|i| values[start + i * step]));
    let scale = 1.0 / (2 * radius + 1) as f32;
    let mut sum: f32 = line.iter().take(radius + 1).sum();
    for i in 0..len {
        values[start + i * step] = sum * scale;
        if let Some(entering) = line.get(i + radius + 1) {
            sum += entering;
        }
        if let Some(leaving) = i.checked_sub(radius).and_then(|j| line.get(j)) {
            sum -= leaving;
        }
    }
}

fn color(rgb: u32, alpha: f64) -> D2D1_COLOR_F {
    let channel = |shift: u32| ((rgb >> shift) & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F { r: channel(16), g: channel(8), b: channel(0), a: alpha.clamp(0.0, 1.0) as f32 }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> D2D_RECT_F {
    D2D_RECT_F { left: x as f32, top: y as f32, right: (x + w) as f32, bottom: (y + h) as f32 }
}

fn rounded(x: f64, y: f64, w: f64, h: f64, radius: f64) -> D2D1_ROUNDED_RECT {
    let radius = radius.clamp(0.0, w.min(h) / 2.0) as f32;
    D2D1_ROUNDED_RECT { rect: rect(x, y, w, h), radiusX: radius, radiusY: radius }
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        with_factories(|f| {
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            // SAFETY: las propiedades son locales y válidas; el bitmap vive en `Canvas`
            // tanto como el render target que pinta en él.
            unsafe {
                let bitmap =
                    f.wic.CreateBitmap(width, height, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnDemand).ok()?;
                let target = f.d2d.CreateWicBitmapRenderTarget(&bitmap, &properties).ok()?;
                // Sin ClearType: sobre fondo transparente engorda los trazos.
                target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                target.BeginDraw();
                target.Clear(Some(&D2D1_COLOR_F::default()));
                Some(Self { bitmap, target, factory: f.d2d.clone(), width, height })
            }
        })
    }

    /// Rectángulo redondeado relleno.
    pub fn fill_rounded(&self, x: f64, y: f64, w: f64, h: f64, radius: f64, rgb: u32, alpha: f64) {
        // SAFETY: estructuras locales; el pincel vive durante el dibujo.
        unsafe {
            let Ok(brush) = self.target.CreateSolidColorBrush(&color(rgb, alpha), None) else { return };
            self.target.FillRoundedRectangle(&rounded(x, y, w, h, radius), &brush);
        }
    }

    /// `image` escalada a la caja, recortada con esquinas de `radius`.
    pub fn draw_image(&self, image: &Image, x: f64, y: f64, w: f64, h: f64, radius: f64) {
        let pixel_format = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
        let properties = D2D1_BITMAP_PROPERTIES { pixelFormat: pixel_format, dpiX: 96.0, dpiY: 96.0 };
        let size = D2D_SIZE_U { width: image.width, height: image.height };
        // SAFETY: `pixels` tiene ancho × 4 × alto bytes (sin relleno, `pitch` = ancho × 4)
        // y vive durante la copia que hace `CreateBitmap`.
        unsafe {
            let Ok(bitmap) =
                self.target.CreateBitmap(size, Some(image.pixels.as_ptr().cast()), image.width * 4, &properties)
            else {
                return;
            };
            let clip = radius > 0.0;
            if clip {
                let Ok(geometry) = self.factory.CreateRoundedRectangleGeometry(&rounded(x, y, w, h, radius)) else { return };
                let parameters = D2D1_LAYER_PARAMETERS {
                    contentBounds: rect(x, y, w, h),
                    geometricMask: std::mem::ManuallyDrop::new(Some(geometry.into())),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Matrix3x2::identity(),
                    opacity: 1.0,
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS_NONE,
                };
                // Desde Windows 8, `PushLayer` admite capa nula (la gestiona Direct2D).
                self.target.PushLayer(&parameters, None);
                // La geometría se soltó al apilar la capa: Direct2D guarda su propia referencia.
                drop(std::mem::ManuallyDrop::into_inner(parameters.geometricMask));
            }
            self.target.DrawBitmap(&bitmap, Some(&rect(x, y, w, h)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
            if clip {
                self.target.PopLayer();
            }
        }
    }

    /// `text` con la esquina superior izquierda de su caja en (`x`, `y`).
    pub fn draw_text(&self, text: &Text, x: f64, y: f64) {
        // SAFETY: el layout y el pincel viven durante la llamada.
        unsafe {
            let Ok(brush) = self.target.CreateSolidColorBrush(&color(text.rgb, 1.0), None) else { return };
            let origin = Vector2 { X: x as f32, Y: y as f32 };
            self.target.DrawTextLayout(origin, &text.layout, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        }
    }

    /// Termina de pintar y devuelve los píxeles.
    pub fn finish(self) -> Option<Bitmap> {
        let (width, height) = (self.width as usize, self.height as usize);
        let mut data = vec![0u8; width * 4 * height];
        // SAFETY: `data` tiene `stride` × alto bytes; el render target ya no pinta.
        unsafe {
            if let Err(e) = self.target.EndDraw(None, None) {
                log::debug!("Direct2D: {e}");
                return None;
            }
            self.bitmap.CopyPixels(std::ptr::null(), (width * 4) as u32, &mut data).ok()?;
        }
        Some(Bitmap { width, height, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGO: &[u8] = include_bytes!("../../../../resources/platforms/twitch.png");

    fn font(size: f64) -> Font {
        Font { family: Family::System, size, weight: Weight::Bold, tabular: false }
    }

    #[test]
    fn text_is_measured_by_size() {
        let small = Text::new("Hola mundo", &font(20.0), 0xFFFFFF).unwrap();
        let big = Text::new("Hola mundo", &font(40.0), 0xFFFFFF).unwrap();
        assert!(small.width > 40.0 && small.height > 15.0, "{} × {}", small.width, small.height);
        assert!((big.width / small.width - 2.0).abs() < 0.2);
        assert!(Text::new("", &font(20.0), 0).is_none());
        // Con cifras tabulares, todas miden lo mismo.
        let tabular = Font { tabular: true, ..font(30.0) };
        let ones = Text::new("11:11", &tabular, 0).unwrap();
        let eights = Text::new("88:88", &tabular, 0).unwrap();
        assert!((ones.width - eights.width).abs() < 0.01);
    }

    #[test]
    fn canvas_paints_shapes_text_and_images() {
        let canvas = Canvas::new(120, 60).unwrap();
        canvas.fill_rounded(0.0, 0.0, 60.0, 60.0, 0.0, 0xFF0000, 1.0);
        let logo = decode(LOGO).unwrap();
        canvas.draw_image(&logo, 60.0, 0.0, 60.0, 60.0, 30.0);
        canvas.draw_text(&Text::new("Hi", &font(30.0), 0x00FF00).unwrap(), 4.0, 4.0);
        let bitmap = canvas.finish().unwrap();
        assert_eq!((bitmap.width(), bitmap.height()), (120, 60));
        // Rojo opaco en BGRA, lejos del texto.
        assert_eq!(&bitmap.row(55).unwrap()[50 * 4..50 * 4 + 4], &[0, 0, 255, 255]);
        // La esquina de la imagen redondeada queda transparente.
        assert_eq!(bitmap.row(0).unwrap()[119 * 4 + 3], 0);
        // El texto verde está dentro.
        let green = (0..30).any(|y| bitmap.row(y).unwrap().chunks_exact(4).take(50).any(|p| p[1] > 200 && p[2] < 80));
        assert!(green);
    }

    #[test]
    fn drop_shadow_spreads_below_without_tinting() {
        // Un cuadrado blanco opaco de 4 × 4 en el centro de 20 × 20.
        let (width, height) = (20, 20);
        let mut data = vec![0u8; width * height * 4];
        for y in 8..12 {
            for x in 8..12 {
                data[(y * width + x) * 4..][..4].copy_from_slice(&[255; 4]);
            }
        }
        let mut bitmap = Bitmap { width, height, data };
        bitmap.add_drop_shadow(4.0, 2.0, 0.9);
        let pixel = |x: usize, y: usize| &bitmap.row(y).unwrap()[x * 4..x * 4 + 4];
        assert_eq!(pixel(9, 9), &[255; 4], "el contenido no cambia");
        let (above, below) = (pixel(9, 6)[3], pixel(9, 13)[3]);
        assert!(below > 0 && below > above, "la sombra cae hacia abajo: {above} / {below}");
        assert_eq!(&pixel(9, 13)[..3], &[0, 0, 0], "la sombra es negra");
        assert_eq!(pixel(0, 0)[3], 0, "lejos no hay sombra");
    }

    #[test]
    fn drop_shadow_without_blur_or_alpha() {
        let mut bitmap = Bitmap { width: 3, height: 3, data: vec![0; 36] };
        bitmap.data[4 * 4 + 3] = 255;
        bitmap.add_drop_shadow(0.0, 1.0, 0.5);
        // Sin desenfoque: la copia bajada una fila, a media opacidad.
        assert_eq!(bitmap.row(2).unwrap()[4 + 3], 128);
        let before = bitmap.data.clone();
        bitmap.add_drop_shadow(5.0, 1.0, 0.0);
        assert_eq!(bitmap.data, before);
    }

    #[test]
    fn images_decode_from_memory_and_reject_garbage() {
        let logo = decode(LOGO).unwrap();
        assert!(logo.width > 0 && logo.pixels().len() == (logo.width * logo.height * 4) as usize);
        assert!(decode(b"no es una imagen").is_none());
        assert!(decode_file("C:/no/existe.png").is_none());
    }
}
