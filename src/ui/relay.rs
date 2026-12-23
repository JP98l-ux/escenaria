//! Ajustes → Emisión → Multistream Relay: el servidor y a qué plataformas
//! reenvía. Cada orden va por SSH en segundo plano y devuelve el estado nuevo.
//! De un servidor ajeno sólo se piden la URL y la clave de entrada.

use super::main_view::MainView;
use super::palette;
use crate::i18n::tr;
use crate::relay::{self, RelayCommand, RelayError, RelayPlatform, RelayServer, RelayState, RelayTarget};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

#[derive(Clone, Debug, PartialEq)]
enum Status {
    /// Aún no se ha consultado (o falta el servidor).
    Idle,
    Ready(RelayState),
    Failed(RelayError),
}

pub struct RelayPanel {
    main: Entity<MainView>,
    /// Servidor, usuario y ruta de la clave SSH; URL de entrada RTMP y clave de
    /// emisión del servidor propio, y las del ajeno.
    inputs: [Entity<InputState>; 7],
    status: Status,
    /// Hay una orden en curso: los controles esperan a su respuesta.
    busy: bool,
    /// La última orden cambió algo: se avisa de que vale desde el próximo directo.
    changed: bool,
    _subs: Vec<Subscription>,
}

type SetField = fn(&mut RelayServer, String);

impl RelayPanel {
    /// `saved` llega aparte: se crea dentro de un `update` de `MainView`, que no se puede leer.
    pub fn new(main: Entity<MainView>, saved: RelayServer, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let set_host: SetField = |s, v| s.host = v;
        let set_user: SetField = |s, v| s.user = v;
        let set_key: SetField = |s, v| s.key_path = v;
        let set_ingest: SetField = |s, v| s.ingest_url = v;
        let set_stream_key: SetField = |s, v| s.stream_key = v;
        let set_other_url: SetField = |s, v| s.other_url = v;
        let set_other_key: SetField = |s, v| s.other_key = v;
        let mut subs = Vec::new();
        let inputs = [
            (saved.host.clone(), tr("Servidor (IP o dominio)", "Server (IP or domain)"), false, set_host),
            (saved.user.clone(), tr("Usuario SSH (p. ej. ubuntu)", "SSH user (e.g. ubuntu)"), false, set_user),
            (saved.key_path.clone(), tr("Ruta de la clave SSH privada", "Path to the private SSH key"), false, set_key),
            (saved.ingest_url.clone(), tr("URL de entrada (rtmp://servidor/app)", "Ingest URL (rtmp://server/app)"), false, set_ingest),
            (saved.stream_key.clone(), tr("Clave de emisión del relay", "Relay stream key"), true, set_stream_key),
            (saved.other_url.clone(), tr("URL del servidor (rtmp:// o rtmps://)", "Server URL (rtmp:// or rtmps://)"), false, set_other_url),
            (saved.other_key.clone(), tr("Clave de emisión", "Stream key"), true, set_other_key),
        ]
        .map(|(value, placeholder, masked, set)| {
            let state =
                cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder).masked(masked));
            subs.push(cx.subscribe(&state, move |this: &mut Self, state, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::Change) {
                    return;
                }
                let value = state.read(cx).value().trim().to_string();
                this.main.update(cx, |m, cx| {
                    set(&mut m.config.relay, value);
                    m.settings_changed(cx);
                });
                cx.notify();
            }));
            state
        });
        let mut this = Self { main, inputs, status: Status::Idle, busy: false, changed: false, _subs: subs };
        if saved.target == RelayTarget::Own && saved.is_configured() {
            this.run(saved, RelayCommand::Status, cx);
        }
        this
    }

    fn set_target(&mut self, target: RelayTarget, cx: &mut Context<Self>) {
        // A mitad de directo cambiaría a qué se conecta: sólo antes de empezar.
        if self.main.read(cx).engine.is_streaming() {
            return;
        }
        self.main.update(cx, |m, cx| {
            m.config.relay.target = target;
            m.settings_changed(cx);
        });
        let pending = self.status == Status::Idle && self.main.read(cx).config.relay.is_configured();
        if target == RelayTarget::Own && pending {
            self.send(RelayCommand::Status, cx);
        }
        cx.notify();
    }

    fn send(&mut self, command: RelayCommand, cx: &mut Context<Self>) {
        let server = self.main.read(cx).config.relay.clone();
        self.run(server, command, cx);
    }

    fn run(&mut self, server: RelayServer, command: RelayCommand, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let task = cx.background_spawn(async move { relay::run(&server, command) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| this.finish(command, result, cx)).ok();
        })
        .detach();
    }

    fn finish(&mut self, command: RelayCommand, result: Result<RelayState, RelayError>, cx: &mut Context<Self>) {
        self.busy = false;
        self.status = match result {
            Ok(state) => {
                self.changed |= command != RelayCommand::Status;
                Status::Ready(state)
            }
            Err(error) => Status::Failed(error),
        };
        cx.notify();
    }

    fn platform_row(&self, platform: RelayPlatform, state: &RelayState, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let dest = state.destination(platform);
        let has_key = dest.is_some_and(|d| d.has_key);
        let enabled = dest.is_some_and(|d| d.enabled);
        let test = dest.is_some_and(|d| d.test);
        let chip = |text: &'static str, color: Hsla| {
            div().px_1p5().rounded(theme.radius).bg(color.opacity(0.15)).text_color(color).text_xs().child(text)
        };
        h_flex()
            .gap_3()
            .py_1()
            .child(div().w(px(90.)).text_sm().child(platform.label()))
            .child(
                Switch::new(("relay-platform", platform as usize))
                    .checked(enabled)
                    .disabled(self.busy || !has_key)
                    .on_change(cx.listener(move |this, on: &bool, _, cx| {
                        this.send(RelayCommand::SetEnabled(Some(platform), *on), cx)
                    })),
            )
            .when(state.is_live(platform), |el| el.child(chip(tr("En vivo", "Live"), palette::live())))
            .when(dest.is_none() || !has_key, |el| el.child(chip(tr("Sin clave", "No key"), palette::warn())))
            .when(platform == RelayPlatform::Twitch && has_key, |el| {
                el.child(
                    h_flex()
                        .ml_4()
                        .gap_2()
                        .child(
                            Switch::new("relay-twitch-test")
                                .small()
                                .checked(test)
                                .disabled(self.busy)
                                .on_change(cx.listener(|this, on: &bool, _, cx| this.send(RelayCommand::TwitchTest(*on), cx))),
                        )
                        .child(div().text_xs().text_color(theme.muted_foreground).child(tr(
                            "Modo prueba (emite sin que nadie lo vea)",
                            "Test mode (streams without anyone seeing it)",
                        ))),
                )
            })
    }

    /// Cómo se emite: con Escenaria directo a cada plataforma o una sola señal al relay.
    fn ingest_block(&self, cx: &mut Context<Self>) -> Div {
        let m = self.main.read(cx);
        let relay = &m.config.relay;
        let via_relay = relay.stream_via_relay;
        let ingest_error = relay.ingest_error();
        let unencrypted = ingest_error.is_none() && relay.is_ingest_unencrypted();
        let can_enable = relay.is_ingest_configured() && ingest_error.is_none();
        let streaming = m.engine.is_streaming();
        let theme = cx.theme().clone();
        let [_, _, _, own_url, own_key, other_url, other_key] = &self.inputs;
        let own = relay.target == RelayTarget::Own;
        let (ingest, stream_key) = if own { (own_url, own_key) } else { (other_url, other_key) };
        let main = self.main.clone();
        v_flex()
            .gap_2()
            .pt_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().text_sm().child(tr("Emitir vía relay", "Stream via relay")))
                    .child(
                        Switch::new("relay-stream-via")
                            .checked(via_relay)
                            // A mitad de directo cambiaría a qué se conecta: sólo antes de empezar.
                            .disabled(streaming || (!via_relay && !can_enable))
                            .on_change(move |on: &bool, _, cx| {
                                main.update(cx, |m, cx| {
                                    m.config.relay.stream_via_relay = *on;
                                    m.settings_changed(cx);
                                })
                            }),
                    ),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(if via_relay {
                tr(
                    "Escenaria sube una sola señal al relay; Twitch, Kick y YouTube del lienzo principal no se emiten \
                     directos. Los verticales y los demás destinos siguen igual.",
                    "Escenaria uploads a single stream to the relay; Twitch, Kick and YouTube on the main canvas aren't \
                     streamed directly. Vertical and other destinations are unaffected.",
                )
            } else if !own {
                tr(
                    "Apagado, Escenaria emite directo a cada destino activo. Encendido, sube una sola señal a este servidor.",
                    "When off, Escenaria streams directly to each active destination. When on, it uploads a single stream to this server.",
                )
            } else {
                tr(
                    "Apagado, Escenaria emite directo a cada destino activo. Encendido, usa la URL y la clave que \
                     ponías en OBS para tu relay.",
                    "When off, Escenaria streams directly to each active destination. When on, it uses the URL and \
                     key you used in OBS for your relay.",
                )
            }))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(ingest).small().disabled(streaming)))
                    .child(div().w(px(180.)).child(Input::new(stream_key).small().mask_toggle().disabled(streaming))),
            )
            .when_some(ingest_error, |el, error| {
                el.child(div().text_xs().text_color(theme.danger).child(error))
            })
            .when(unencrypted, |el| {
                el.child(div().text_xs().text_color(palette::warn()).child(tr(
                    "Con rtmp:// la clave y el vídeo viajan sin cifrar. Si el servidor admite rtmps://, úsalo.",
                    "With rtmp:// the key and video travel unencrypted. Use rtmps:// if the server supports it.",
                )))
            })
            .when(streaming, |el| {
                el.child(div().text_xs().text_color(theme.muted_foreground).child(tr(
                    "Para cambiar entre relay y emisión directa, detén la transmisión.",
                    "Stop streaming to switch between the relay and direct streaming.",
                )))
            })
    }

    fn status_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        match &self.status {
            Status::Idle if self.busy => div().text_sm().text_color(muted).child(tr("Conectando…", "Connecting…")).into_any_element(),
            Status::Idle => div()
                .text_sm()
                .text_color(muted)
                .child(tr("Completa los datos del servidor y pulsa «Conectar».", "Fill in the server details and press “Connect”."))
                .into_any_element(),
            Status::Failed(error) => {
                div().text_sm().text_color(cx.theme().danger).child(error.to_string()).into_any_element()
            }
            Status::Ready(state) => {
                let state = state.clone();
                v_flex()
                    .children(RelayPlatform::ALL.map(|platform| self.platform_row(platform, &state, cx)))
                    .when(self.changed, |el| {
                        el.child(div().pt_1().text_xs().text_color(muted).child(tr(
                            "Listo: se aplica la próxima vez que empieces a emitir.",
                            "Done: it applies the next time you start streaming.",
                        )))
                    })
                    .into_any_element()
            }
        }
    }
}

impl RelayPanel {
    /// Conexión SSH y plataformas del servidor propio.
    fn own_server_block(&self, cx: &mut Context<Self>) -> Div {
        let configured = self.main.read(cx).config.relay.is_configured();
        let ready = matches!(self.status, Status::Ready(_));
        let [host, user, key, ..] = &self.inputs;
        let guide = tr("docs/RELAY-ORACLE.md", "docs/RELAY.md");
        v_flex()
            .gap_2()
            .child(
                h_flex().child(
                    Button::new("relay-guide")
                        .link()
                        .xsmall()
                        .icon(IconName::ExternalLink)
                        .label(tr("¿No tienes servidor? Aprende a crearlo", "No server yet? Learn how to set one up"))
                        .on_click(move |_, _, cx| cx.open_url(&super::about::repo_file_url(guide))),
                ),
            )
            .child(h_flex().gap_2().child(div().flex_1().child(Input::new(host).small())).child(div().w(px(180.)).child(Input::new(user).small())))
            .child(Input::new(key).small())
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("relay-refresh")
                            .outline()
                            .small()
                            .label(if ready { tr("Actualizar", "Refresh") } else { tr("Conectar", "Connect") })
                            .loading(self.busy)
                            .disabled(!configured || self.busy)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.send(RelayCommand::Status, cx))),
                    )
                    .when(ready, |el| {
                        el.child(
                            Button::new("relay-all-on")
                                .ghost()
                                .small()
                                .label(tr("Activar todas", "Turn all on"))
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.send(RelayCommand::SetEnabled(None, true), cx)
                                })),
                        )
                        .child(
                            Button::new("relay-all-off")
                                .ghost()
                                .small()
                                .label(tr("Desactivar todas", "Turn all off"))
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.send(RelayCommand::SetEnabled(None, false), cx)
                                })),
                        )
                    }),
            )
            .child(self.status_block(cx))
    }
}

impl Render for RelayPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.main.read(cx);
        let target = m.config.relay.target;
        let streaming = m.engine.is_streaming();
        let theme = cx.theme().clone();
        v_flex()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(theme.border)
            .child(div().text_sm().font_semibold().child("Multistream Relay"))
            .child(
                TabBar::new("relay-target")
                    .segmented()
                    .small()
                    .selected_index(RelayTarget::ALL.iter().position(|t| *t == target).unwrap_or(0))
                    .children(RelayTarget::ALL.map(|t| Tab::new().label(t.label()).disabled(streaming)))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| this.set_target(RelayTarget::ALL[*ix], cx))),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(match target {
                RelayTarget::Own => tr(
                    "Tu servidor recibe la emisión y la reenvía a las plataformas que actives aquí.",
                    "Your server receives the stream and forwards it to the platforms you turn on here.",
                ),
                RelayTarget::Other => tr(
                    "Un servicio de multistream o cualquier servidor RTMP recibe la emisión y la reenvía. Las \
                     plataformas se activan en su web, no aquí.",
                    "A multistream service or any RTMP server receives the stream and forwards it. Platforms are \
                     turned on at their website, not here.",
                ),
            }))
            .when(target == RelayTarget::Own, |el| el.child(self.own_server_block(cx)))
            .child(self.ingest_block(cx))
    }
}
