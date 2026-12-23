//! Fuente «Alertas de Twitch»: suscripciones y regalos.
//!
//! Sus capas no entran en la salida común del lienzo: `compose_at` las aparta y
//! el bucle de render las pone encima de una copia del frame que sólo reciben
//! los codificadores de Twitch (y el preview, donde la interfaz las marca).

use super::*;
use crate::config::{TwitchAlert, TwitchAlertStyle};
use std::sync::Arc;
use std::time::Instant;

/// La alerta que se ve y su animación (la misma que la del mensaje destacado).
#[derive(Default)]
pub(super) struct Shown {
    current: Option<Arc<TwitchAlert>>,
    /// Cuándo empieza a entrar (al acabar de irse la anterior).
    since: Option<Instant>,
    /// La que se está yendo, desde cuándo y dónde estaba.
    leaving: Option<(Arc<TwitchAlert>, Instant, ChatPose)>,
    /// Queda por componer el estado final reposado (ya dentro o ya fuera).
    pub(super) settling: bool,
}

impl Shown {
    fn entrance(&self, clock: Instant) -> ChatPose {
        self.since.map_or(ChatPose::RESTED, |since| ChatPose::entering(clock.saturating_duration_since(since)))
    }

    /// La que toca pintar y dónde: la que se va o, en cuanto deja el sitio, la actual.
    fn shown(&self, clock: Instant) -> Option<(Arc<TwitchAlert>, ChatPose)> {
        if let Some((alert, since, from)) = &self.leaving
            && let Some(pose) = from.leaving(clock.saturating_duration_since(*since))
        {
            return Some((alert.clone(), pose));
        }
        self.current.as_ref().map(|alert| (alert.clone(), self.entrance(clock)))
    }

    pub(super) fn animating(&self, clock: Instant) -> bool {
        match &self.current {
            Some(_) => self.since.is_some_and(|since| clock < since + CHAT_ENTRANCE),
            None => self.leaving.as_ref().is_some_and(|(_, since, _)| clock < *since + CHAT_EXIT),
        }
    }

    fn set(&mut self, alert: Option<Arc<TwitchAlert>>, clock: Instant) {
        if self.current == alert {
            return;
        }
        // La misma alerta con su foto ya descargada no vuelve a entrar.
        let same = matches!((&self.current, &alert), (Some(old), Some(new)) if old.key == new.key);
        if !same {
            let pose = self.entrance(clock);
            if let Some(old) = self.current.take().filter(|_| pose.opacity > 0.0) {
                self.leaving = Some((old, clock, pose));
            }
            let free = self.leaving.as_ref().map_or(clock, |(_, since, _)| clock.max(*since + CHAT_EXIT));
            self.since = alert.is_some().then_some(free);
            self.settling = true;
        }
        self.current = alert;
    }
}

/// Capas que sólo van a Twitch, para ponerlas encima del frame común.
pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    /// Es una prueba del editor: sólo para el preview.
    pub preview_only: bool,
}

impl Compositor {
    /// Muestra (o quita) una alerta en las fuentes «Alertas de Twitch».
    pub fn set_twitch_alert(&mut self, alert: Option<Arc<TwitchAlert>>) {
        self.alert.set(alert, self.clock);
    }

    /// Las capas de Twitch del último `compose` (y las olvida).
    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        let layers = std::mem::take(&mut self.twitch_layers);
        let preview_only = std::mem::take(&mut self.twitch_preview_only);
        (!layers.is_empty()).then_some(TwitchLayers { layers, preview_only })
    }

    /// Hay una alerta que pintar (o que se está yendo).
    pub fn shows_twitch_alert(&self) -> bool {
        self.alert.shown(self.clock).is_some()
    }

    pub(super) fn compose_twitch_alerts(&mut self, source: &Source, style: &TwitchAlertStyle) {
        let shown = self.alert.shown(self.clock).filter(|(alert, _)| alert.test || style.shows(alert.event));
        let Some((alert, pose)) = shown else {
            // Ya se ha ido (o no había): sobra su tarjeta.
            self.cache.borrow_mut().remove(&source.id);
            return;
        };
        let wrap = source.w.max(160.0);
        let drawing = Instant::now();
        let mut drawn = false;
        let image = self.cached(source, ImageDetail::TwitchAlert(alert.clone(), wrap), |this| {
            drawn = true;
            text_context(|| this.rasterize_card_pooled(&alert_card(&alert, style, wrap)?))
        });
        // Lo que tarda en dibujarse no se descuenta de su entrada: no la empieza a saltos.
        if drawn && let Some(since) = &mut self.alert.since {
            *since += drawing.elapsed();
        }
        let Some(frame) = image else { return };
        let (iw, ih) = (frame.buffer.width() as f32, frame.buffer.height() as f32);
        if iw < 1.0 || ih < 1.0 {
            return;
        }
        self.note_size(source.id, (iw, ih));
        // Centrada en su rectángulo; si no cabe, se reduce.
        let fit = (source.w / iw).min(source.h / ih).min(1.0);
        let (w, h) = (iw * fit, ih * fit);
        let x = source.x + (source.w - w) / 2.0;
        let y = source.y + (source.h - h) / 2.0 + pose.drop * (h * 0.4).clamp(16.0, 64.0);
        let opacity = source.opacity * pose.opacity;
        let size = style.size.clamp(8.0, 400.0) * fit;
        let radius = (size as f64 * CHAT_RADIUS) as f32;
        let blur = (size * 0.6).clamp(6.0, 48.0);
        self.twitch_layers.push(Layer {
            content: LayerContent::Color(0),
            x: x - blur * 1.5,
            y: y - blur * 1.5 + blur * 0.45,
            w: w + blur * 3.0,
            h: h + blur * 3.0,
            opacity: opacity * style.bg_opacity.clamp(0.0, 1.0),
            region: FULL_REGION,
            fx: LayerFx {
                shape: Some(Shape { w, h, radius, border: 0.0, border_rgb: 0 }),
                shadow: Some((blur, 0.45)),
                ..LayerFx::default()
            },
        });
        self.twitch_layers.push(Layer {
            content: LayerContent::Frame(LayerFrame::Raster(frame)),
            x,
            y,
            w,
            h,
            opacity,
            region: FULL_REGION,
            fx: LayerFx::default(),
        });
        self.twitch_preview_only |= alert.test;
    }
}

/// Tamaño de la tarjeta de una alerta (para pruebas).
#[cfg(test)]
pub fn alert_size(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<(f32, f32)> {
    text_context(|| alert_card(alert, style, max_width).map(|card| card.pixel_size()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scene;
    use std::time::Duration;

    fn alert(key: u64) -> Arc<TwitchAlert> {
        Arc::new(TwitchAlert {
            key,
            name: "midudev".into(),
            color: 0xFF4500,
            title: "Suscripción de nivel 1 · 5 meses".into(),
            text: "¡Gracias por los directos!".into(),
            ..Default::default()
        })
    }

    fn scene() -> Scene {
        let mut scene = Scene::new("Prueba");
        scene.sources.push(Source::new("Color", SourceKind::Color { rgb: 0x202020 }, (1920, 1080)));
        let kind = SourceKind::TwitchAlerts(TwitchAlertStyle::default());
        scene.sources.push(Source::new("Alertas", kind, (1920, 1080)));
        scene
    }

    #[test]
    fn alerts_stay_out_of_the_common_frame() {
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        comp.set_canvas(1920, 1080);
        let scene = scene();
        let start = Instant::now();
        comp.set_clock(start);
        assert_eq!(comp.compose(&scene, |_| None).len(), 1, "sin alerta, sólo el color");
        assert!(comp.take_twitch_layers().is_none());

        comp.set_twitch_alert(Some(alert(1)));
        assert!(comp.animating(), "entra animada");
        comp.set_clock(start + Duration::from_secs(1));
        let layers = comp.compose(&scene, |_| None);
        assert_eq!(layers.len(), 1, "la alerta no entra en el frame común");
        let twitch = comp.take_twitch_layers().expect("capas de Twitch");
        assert_eq!(twitch.layers.len(), 2, "sombra y tarjeta");
        assert!(!twitch.preview_only);
        assert!(comp.take_twitch_layers().is_none(), "se toman una vez");

        // Se renderiza encima de la salida común, como en el bucle de render.
        let out = comp.render(&layers, Target::Program).unwrap();
        let mut variant = vec![comp.full_layer(out, 1.0)];
        variant.extend(twitch.layers);
        assert!(comp.render(&variant, Target::Program).is_some());

        // Al quitarla sale animada y después ya no se pinta.
        comp.set_twitch_alert(None);
        assert!(comp.shows_twitch_alert());
        comp.set_clock(start + Duration::from_secs(3));
        comp.compose(&scene, |_| None);
        assert!(comp.take_twitch_layers().is_none());
        assert!(!comp.shows_twitch_alert());
    }

    #[test]
    fn test_alerts_are_preview_only_and_ignore_the_filters() {
        let mut comp = Compositor::new(GpuResources::prepare().unwrap());
        comp.set_canvas(1920, 1080);
        let mut scene = scene();
        let SourceKind::TwitchAlerts(style) = &mut scene.sources[1].kind else { unreachable!() };
        style.subscriptions = false;
        let start = Instant::now();
        comp.set_clock(start);
        comp.set_twitch_alert(Some(alert(1)));
        comp.set_clock(start + Duration::from_secs(1));
        comp.compose(&scene, |_| None);
        assert!(comp.take_twitch_layers().is_none(), "esta fuente no muestra suscripciones");

        comp.set_twitch_alert(Some(Arc::new(TwitchAlert { test: true, ..(*alert(2)).clone() })));
        comp.set_clock(start + Duration::from_secs(2));
        comp.compose(&scene, |_| None);
        assert!(comp.take_twitch_layers().expect("la prueba sí se ve").preview_only);
    }

    #[test]
    fn card_grows_with_the_message() {
        let style = TwitchAlertStyle::default();
        let (w, h) = alert_size(&alert(1), &style, 800.0).expect("tarjeta");
        assert!(w > 200.0 && w <= 800.0, "{w}");
        let quiet = TwitchAlertStyle { message: false, ..style.clone() };
        let (_, short) = alert_size(&alert(1), &quiet, 800.0).unwrap();
        assert!(short < h, "sin mensaje es más baja: {short} vs {h}");
        let long = TwitchAlert { text: "Un mensaje muy largo que no cabe en una sola línea de la tarjeta de la alerta".repeat(2), ..(*alert(1)).clone() };
        let (lw, lh) = alert_size(&long, &style, 800.0).unwrap();
        assert!(lw <= 800.0 && lh > h, "se parte en líneas: {lw}×{lh}");
    }
}
