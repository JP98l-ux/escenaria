// Maquetado de las tarjetas (textos, cuentas atrás, mensajes del chat y alertas),
// común a los dos sistemas. Se incluye en `compositor.rs` con `include!`.
//
// Cada backend (`cards_mac.rs`, `cards_windows.rs`) aporta los tipos de
// geometría (`Point`, `Size`, `Rect`), las fuentes (`Font`, `bold_font`,
// `system_font`, `countdown_font`, `alert_font`), los textos medidos
// (`TextBlock`, `text_block`), las imágenes (`CardBitmap`, `bitmap_size`,
// `decode_bitmap`) y el rasterizado (`rasterize_card_with_pool`).
//
// Las coordenadas tienen el origen abajo a la izquierda.

/// Grosor de una fuente, sin depender del sistema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontWeight {
    Regular,
    Medium,
    Semibold,
    Bold,
    Black,
}

impl From<CountdownWeight> for FontWeight {
    fn from(weight: CountdownWeight) -> Self {
        match weight {
            CountdownWeight::Regular => Self::Regular,
            CountdownWeight::Semibold => Self::Semibold,
            CountdownWeight::Bold => Self::Bold,
            CountdownWeight::Black => Self::Black,
        }
    }
}

/// Rectángulo redondeado relleno de un color.
struct Fill {
    rect: Rect,
    rgb: u32,
    alpha: f64,
    radius: f64,
}

impl Fill {
    /// Ocupa toda la tarjeta (el fondo).
    fn whole(size: (f64, f64), rgb: u32, alpha: f64, radius: f64) -> Self {
        Self { rect: Rect::new(Point::new(0.0, 0.0), Size::new(size.0, size.1)), rgb, alpha, radius }
    }
}

/// Imagen hecha de rectángulos redondeados (el primero, el fondo) y textos
/// encima, en coordenadas con el origen abajo a la izquierda.
struct Card {
    size: (f64, f64),
    /// Se pintan en orden, antes que las imágenes y los textos.
    fills: Vec<Fill>,
    images: Vec<CardImage>,
    /// Cada texto con la esquina inferior izquierda de su caja.
    texts: Vec<(TextBlock, Point)>,
    /// Desenfoque de la sombra de imágenes y textos (0 = sin sombra).
    shadow: f64,
}

struct CardImage {
    image: CardBitmap,
    rect: Rect,
    radius: f64,
}

impl CardImage {
    /// `image` entera y centrada en `area`, sin deformarla.
    fn contained(image: CardBitmap, area: Rect) -> Self {
        let (iw, ih) = bitmap_size(&image);
        let (iw, ih) = (iw.max(1.0), ih.max(1.0));
        let scale = (area.size.width / iw).min(area.size.height / ih);
        let (w, h) = (iw * scale, ih * scale);
        let origin =
            Point::new(area.origin.x + (area.size.width - w) / 2.0, area.origin.y + (area.size.height - h) / 2.0);
        Self { image, rect: Rect::new(origin, Size::new(w, h)), radius: 0.0 }
    }
}

impl Card {
    /// Un texto suelto, del tamaño de su caja.
    fn text(block: TextBlock) -> Self {
        let size = (block.extent.size.width.ceil(), block.extent.size.height.ceil());
        Self { size, fills: Vec::new(), images: Vec::new(), texts: vec![(block, Point::new(0.0, 0.0))], shadow: 0.0 }
    }

    fn pixel_size(&self) -> (f32, f32) {
        (self.size.0.ceil() as f32, self.size.1.ceil() as f32)
    }
}

fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card> {
    let font = bold_font(size.clamp(4.0, 2000.0) as f64);
    text_block(text, &font, rgb).map(Card::text)
}

/// Inicial del autor para su círculo: la primera letra o cifra del nombre (sin
/// la @ de YouTube), en mayúscula.
fn chat_initial(name: &str) -> Option<String> {
    let name = name.trim();
    let first = name.chars().find(|c| c.is_alphanumeric()).or_else(|| name.chars().next())?;
    Some(first.to_uppercase().collect())
}

/// Ocupa en el texto el sitio de un emoji con imagen.
const EMOTE: char = '\u{FFFC}';
/// Al principio del texto, deja un hueco para lo que vaya delante.
const LEAD: char = '\u{FFFB}';

/// El texto del mensaje con `EMOTE` en lugar de cada emoji con imagen, y esas
/// imágenes en orden. Las que no se pueden leer se quedan como texto; las que aún
/// no han llegado (sin bytes), como un hueco.
fn chat_text(chat: &ChatHighlight) -> (String, Vec<Option<CardBitmap>>) {
    rich_text(&chat.text, &chat.emotes)
}

/// Ver `chat_text`.
fn rich_text(
    message: &str,
    emotes: &[(std::ops::Range<usize>, std::sync::Arc<[u8]>)],
) -> (String, Vec<Option<CardBitmap>>) {
    let (mut text, mut images, mut at) = (String::new(), Vec::new(), 0);
    let plain = |part: &str| part.replace([EMOTE, LEAD], "");
    for (range, bytes) in emotes {
        let (Some(before), true) = (message.get(at..range.start), message.is_char_boundary(range.end)) else { continue };
        let image = decode_bitmap(bytes);
        if image.is_none() && !bytes.is_empty() {
            continue;
        }
        text.push_str(&plain(before));
        text.push(EMOTE);
        images.push(image);
        at = range.end;
    }
    text.push_str(&plain(message.get(at..).unwrap_or_default()));
    (text, images)
}

/// Tarjeta del mensaje destacado: cabecera con la foto del autor (o un círculo
/// de su color con su inicial) y su nombre (en ese color, que la interfaz ya aclara), y
/// debajo el texto partido en líneas de como mucho `max_width` píxeles, todo
/// sobre una caja redondeada oscura.
fn chat_card(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.2).round();
    // Entre el círculo y el nombre, y entre la cabecera y el mensaje.
    let (beside, below) = ((size * 0.35).round(), (size * 0.35).round());
    let name_font = bold_font(size * 0.8);
    let initial_font = bold_font(size * 0.62);
    let text_font = system_font(size, FontWeight::Medium);
    let inner = (max_width as f64 - pad_x * 2.0).max(size * 4.0);
    let (background, text_color) = chat.background.map_or((CHAT_BACKGROUND, 0xFFFFFF), |rgb| (rgb, chat.color));
    let name = text_block(chat.name.trim(), &name_font, chat.color);
    let (text, emotes) = chat_text(chat);
    let lines = chat_lines(&text, size, inner, 0.0, |text| text_block(text, &text_font, text_color));
    if name.is_none() && lines.is_empty() {
        return None;
    }
    let dims = |block: &TextBlock| (block.extent.size.width.ceil(), block.extent.size.height.ceil());
    let (header_w, header_h) = name.as_ref().map_or((0.0, 0.0), |name| {
        let (w, h) = dims(name);
        (avatar + beside + w, avatar.max(h))
    });
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let lines_h: f64 = lines.iter().map(|line| line.height).sum();
    let spacing = if name.is_some() && !lines.is_empty() { below } else { 0.0 };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    // Se coloca de arriba abajo; el origen de la tarjeta está abajo.
    let at = |x: f64, top: f64, height: f64| Point::new(x, h - top - height);
    // El color de un Super Chat, sin transparencia para que sea el suyo.
    let mut fills = vec![Fill::whole((w, h), background, if chat.background.is_some() { 1.0 } else { 0.92 }, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    if let Some(name) = name {
        let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
        let circle = Rect::new(at(pad_x, circle_top, avatar), Size::new(avatar, avatar));
        fills.push(Fill { rect: circle, rgb: chat.color, alpha: 1.0, radius: avatar / 2.0 });
        if let Some(image) = chat.avatar.as_deref().and_then(decode_bitmap) {
            images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
        } else if let Some(letter) = chat_initial(&chat.name).and_then(|c| text_block(&c, &initial_font, background)) {
            let (lw, lh) = dims(&letter);
            let origin = at(pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round(), lh);
            texts.push((letter, origin));
        }
        let nh = dims(&name).1;
        texts.push((name, at(pad_x + avatar + beside, pad_y + ((header_h - nh) / 2.0).round(), nh)));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

fn emote_size(size: f64) -> f64 {
    (size * 1.35).round()
}

/// Reparte el texto de un mensaje (ver `chat_text`) en líneas de como mucho
/// `max` píxeles, con sus textos (los crea `block`, a tamaño `size`) y emojis
/// colocados. Si empieza por `LEAD`, deja ahí un hueco de ancho `lead`.
fn chat_lines(text: &str, size: f64, max: f64, lead: f64, block: impl Fn(&str) -> Option<TextBlock>) -> Vec<ChatCardLine> {
    let (emote, space) = (emote_size(size), (size * 0.28).round());
    // Reparte una línea en textos y emojis (`None`), cada uno con su x; y su ancho.
    let place = |line: &str| {
        let (line, mut x) = line.strip_prefix(LEAD).map_or((line, 0.0), |rest| (rest, lead));
        let mut parts = Vec::new();
        for (i, part) in line.split(EMOTE).enumerate() {
            if i > 0 {
                parts.push((x, None));
                x += emote;
            }
            let word = part.trim();
            if part.starts_with(' ') {
                x += space;
            }
            if let Some(block) = block(word) {
                let width = block.extent.size.width;
                parts.push((x, Some(block)));
                x += width;
                if part.ends_with(' ') {
                    x += space;
                }
            }
        }
        (parts, x)
    };
    wrap_lines(text, max, |line| place(line).1)
        .iter()
        .map(|line| {
            let (parts, width) = place(line);
            let height = parts.iter().map(|(_, part): &(f64, Option<TextBlock>)| part.as_ref().map_or(emote, |b| b.extent.size.height.ceil()));
            ChatCardLine { width: width.ceil(), height: height.fold(0.0, f64::max), parts, emote }
        })
        .filter(|line| line.width > 0.0)
        .collect()
}

impl Card {
    /// Pone las líneas de un mensaje, con sus emojis en orden, desde `top` hacia abajo.
    fn add_lines(&mut self, lines: Vec<ChatCardLine>, emotes: Vec<Option<CardBitmap>>, left: f64, mut top: f64) {
        let mut emotes = emotes.into_iter();
        for line in lines {
            for (x, part) in line.parts {
                let height = part.as_ref().map_or(line.emote, |block| block.extent.size.height.ceil());
                let top = top + ((line.height - height) / 2.0).round();
                let origin = Point::new(left + x, self.size.1 - top - height);
                match part {
                    Some(block) => self.texts.push((block, origin)),
                    None => self.images.extend(emotes.next().flatten().map(|image| {
                        CardImage::contained(image, Rect::new(origin, Size::new(line.emote, line.emote)))
                    })),
                }
            }
            top += line.height;
        }
    }
}

/// Línea del mensaje: textos y emojis (`None`), cada uno con su x.
struct ChatCardLine {
    parts: Vec<(f64, Option<TextBlock>)>,
    width: f64,
    height: f64,
    /// Lado de sus emojis.
    emote: f64,
}

/// Tamaño de la tarjeta de un mensaje (para las pruebas).
#[cfg(test)]
pub fn chat_size(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<(f32, f32)> {
    text_context(|| chat_card(chat, style, max_width).map(|card| card.pixel_size()))
}

// ---------- Cuenta atrás ----------

/// Texto de la cuenta atrás con su caja de fondo opcional (esquinas redondeadas).
fn countdown_card(text: &str, style: &CountdownStyle) -> Option<Card> {
    let block = text_block(text, &countdown_font(style), style.rgb)?;
    if !style.background {
        return Some(Card::text(block));
    }
    let pad = style.bg_padding.clamp(0.0, 1000.0).round() as f64;
    let extent = block.extent;
    let (w, h) = (extent.size.width.ceil() + pad * 2.0, extent.size.height.ceil() + pad * 2.0);
    let radius = (style.bg_radius.max(0.0) as f64).min(w.min(h) / 2.0);
    let background = Fill::whole((w, h), style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0) as f64, radius);
    let origin = Point::new(pad - extent.origin.x, pad - extent.origin.y);
    Some(Card { size: (w, h), fills: vec![background], images: Vec::new(), texts: vec![(block, origin)], shadow: 0.0 })
}

/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho (duración
/// completa o texto final), en píxeles de lienzo.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    text_context(|| {
        countdown
            .layout_texts()
            .iter()
            .filter_map(|text| countdown_card(text, &countdown.style))
            .map(|card| card.pixel_size())
            .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
    })
}

// ---------- Alertas de Twitch ----------

/// Tarjeta de la alerta: la foto del autor (o un círculo de su color con su
/// inicial), su nombre y qué ha hecho, y debajo su mensaje partido en líneas de
/// como mucho `max_width` píxeles.
fn alert_card(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0) as f64;
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.9).round();
    let (beside, below) = ((size * 0.45).round(), (size * 0.4).round());
    let name_font = alert_font(style.font, size, FontWeight::Bold);
    let title_font = alert_font(style.font, size * 0.62, FontWeight::Semibold);
    let text_size = size * 0.72;
    let text_font = alert_font(style.font, text_size, FontWeight::Medium);
    let initial_font = bold_font(size * 0.95);
    let name = text_block(alert.name.trim(), &name_font, style.rgb)?;
    let icon = match alert.event {
        TwitchAlertEvent::Subscription | TwitchAlertEvent::Resubscription => "⭐",
        TwitchAlertEvent::Gift => "🎁",
    };
    let title = text_block(&format!("{icon} {}", alert.title.trim()), &title_font, style.rgb);
    let dims = |block: &TextBlock| (block.extent.size.width.ceil(), block.extent.size.height.ceil());
    let (name_w, name_h) = dims(&name);
    let (title_w, title_h) = title.as_ref().map_or((0.0, 0.0), dims);
    let header_h = avatar.max(name_h + title_h);
    let header_w = avatar + beside + name_w.max(title_w);
    let (text, emotes) = if style.message { rich_text(&alert.text, &alert.emotes) } else { Default::default() };
    let inner = (max_width as f64 - pad_x * 2.0).max(size * 4.0);
    let lines = chat_lines(&text, text_size, inner, 0.0, |text| text_block(text, &text_font, style.rgb));
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let lines_h: f64 = lines.iter().map(|line| line.height).sum();
    let spacing = if lines.is_empty() { 0.0 } else { below };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    // Se coloca de arriba abajo; el origen de la tarjeta está abajo.
    let at = |x: f64, top: f64, height: f64| Point::new(x, h - top - height);
    let alpha = style.bg_opacity.clamp(0.0, 1.0) as f64;
    let mut fills = vec![Fill::whole((w, h), style.bg_rgb, alpha, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
    let circle = Rect::new(at(pad_x, circle_top, avatar), Size::new(avatar, avatar));
    fills.push(Fill { rect: circle, rgb: alert.color, alpha: 1.0, radius: avatar / 2.0 });
    if let Some(image) = alert.avatar.as_deref().and_then(decode_bitmap) {
        images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
    } else if let Some(letter) = chat_initial(&alert.name).and_then(|c| text_block(&c, &initial_font, CHAT_BACKGROUND)) {
        let (lw, lh) = dims(&letter);
        let origin = at(pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round(), lh);
        texts.push((letter, origin));
    }
    // Nombre y título, juntos y centrados junto al círculo.
    let left = pad_x + avatar + beside;
    let top = pad_y + ((header_h - name_h - title_h) / 2.0).round();
    texts.push((name, at(left, top, name_h)));
    if let Some(title) = title {
        texts.push((title, at(left, top + name_h, title_h)));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}
