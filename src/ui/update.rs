//! Aviso de versión nueva: al abrir la app se consulta el último Release y, si
//! hay uno más nuevo, una ventana cuenta qué trae. Decide el usuario: actualizar,
//! dejarlo para más tarde o no volver a oír hablar de esa versión. Nunca se
//! instala nada mientras se emite o se graba.

use super::main_view::MainView;
use super::palette;
use crate::i18n::tr;
use crate::update::{self, Release, Staged, Version};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// Margen para que la app termine de abrirse antes de consultar.
const CHECK_DELAY: Duration = Duration::from_secs(4);
/// Cada cuánto se repinta la barra de la descarga.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
const NOTES_HEIGHT: f32 = 300.;

/// Resultado de la última consulta.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    /// Aún no se ha consultado.
    None,
    Running,
    UpToDate,
    Found(Release),
    Failed,
}

/// Lo que se está haciendo con la versión encontrada.
enum Install {
    Idle,
    Downloading(Arc<Download>),
    /// Descargada y comprobada, pero hay un directo o una grabación en marcha.
    Waiting(Staged),
    Failed(SharedString),
}

#[derive(Default)]
struct Download {
    percent: AtomicU32,
    cancelled: AtomicBool,
}

pub struct Updates {
    main: WeakEntity<MainView>,
    pub check: Check,
    install: Install,
}

impl Updates {
    pub fn new(main: WeakEntity<MainView>) -> Self {
        Self { main, check: Check::None, install: Install::Idle }
    }

    /// Consulta al abrir la app, salvo que esté quitada en Ajustes.
    pub fn start(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CHECK_DELAY).await;
            let wanted = this.update(cx, |this, cx| {
                let main = this.main.upgrade();
                main.is_some_and(|main| !main.read(cx).config.ui.skip_update_check)
            });
            if wanted.unwrap_or(false) {
                this.update(cx, |this, cx| this.look(Some(window), cx)).ok();
            }
        })
        .detach();
    }

    /// Busca una versión nueva. Con `offer`, la enseña en esa ventana si se
    /// puede interrumpir y el usuario no pidió omitirla.
    pub fn look(&mut self, offer: Option<AnyWindowHandle>, cx: &mut Context<Self>) {
        if self.check == Check::Running || matches!(self.install, Install::Downloading(_) | Install::Waiting(_)) {
            return;
        }
        self.check = Check::Running;
        cx.notify();
        let result = cx.background_spawn(async { update::check() });
        cx.spawn(async move |this, cx| {
            let result = result.await;
            this.update(cx, |this, cx| this.checked(result, offer, cx)).ok();
        })
        .detach();
    }

    fn checked(&mut self, result: anyhow::Result<Option<Release>>, offer: Option<AnyWindowHandle>, cx: &mut Context<Self>) {
        self.install = Install::Idle;
        self.check = match result {
            Ok(Some(release)) => {
                log::info!("Hay una versión nueva: {}", release.version);
                Check::Found(release)
            }
            Ok(None) => Check::UpToDate,
            Err(e) => {
                log::warn!("No se pudo buscar actualizaciones: {e:#}");
                Check::Failed
            }
        };
        cx.notify();
        let Some(window) = offer.filter(|_| self.pending(cx).is_some() && !self.is_live(cx)) else { return };
        let this = cx.entity();
        // Fuera de este `update`: abrir la ventana vuelve a leer esta entidad.
        cx.defer(move |cx| {
            window.update(cx, |_, window, cx| open(&this, window, cx)).ok();
        });
    }

    pub fn found(&self) -> Option<&Release> {
        match &self.check {
            Check::Found(release) => Some(release),
            _ => None,
        }
    }

    /// Versión nueva que el usuario no ha pedido omitir: la que avisa la barra superior.
    pub fn pending(&self, cx: &App) -> Option<Version> {
        let version = self.found()?.version;
        let main = self.main.upgrade()?;
        (main.read(cx).config.ui.skipped_update != version.to_string()).then_some(version)
    }

    fn is_live(&self, cx: &App) -> bool {
        self.main.upgrade().is_some_and(|main| {
            let engine = &main.read(cx).engine;
            engine.is_streaming() || engine.is_recording()
        })
    }

    fn skip(&mut self, cx: &mut Context<Self>) {
        let (Some(release), Some(main)) = (self.found(), self.main.upgrade()) else { return };
        let version = release.version.to_string();
        main.update(cx, |m, cx| {
            m.config.ui.skipped_update = version;
            m.dirty = true;
            cx.notify();
        });
        cx.notify();
    }

    /// Descarga, comprueba e instala, si el usuario puede escribir en la carpeta
    /// de la app; si no, abre la página de descarga.
    fn begin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(release) = self.found().cloned() else { return };
        if !release.signed || !update::can_write() {
            cx.open_url(&release.page());
            window.close_dialog(cx);
            return;
        }
        let download = Arc::new(Download::default());
        self.install = Install::Downloading(download.clone());
        cx.notify();
        let shared = download.clone();
        let task = cx.background_spawn(async move {
            update::download(release.version, &|percent| {
                shared.percent.store(percent, Ordering::Relaxed);
                !shared.cancelled.load(Ordering::Relaxed)
            })
        });
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            handle
                .update(cx, |_, window, cx| this.update(cx, |this, cx| this.downloaded(&download, result, window, cx)))
                .ok();
        })
        .detach();
        self.repaint_while_downloading(cx);
    }

    fn repaint_while_downloading(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_INTERVAL).await;
                let going = this.update(cx, |this, cx| {
                    cx.notify();
                    matches!(this.install, Install::Downloading(_))
                });
                if !going.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Install::Downloading(download) = &self.install {
            download.cancelled.store(true, Ordering::Relaxed);
        }
        self.install = Install::Idle;
        cx.notify();
    }

    fn dismissed(&mut self, cx: &mut Context<Self>) {
        if matches!(self.install, Install::Downloading(_)) {
            self.cancel(cx);
        }
    }

    fn downloaded(&mut self, download: &Download, result: anyhow::Result<Staged>, window: &mut Window, cx: &mut Context<Self>) {
        if download.cancelled.load(Ordering::Relaxed) {
            return;
        }
        match result {
            Ok(staged) => self.install(staged, window, cx),
            Err(e) => {
                log::warn!("La actualización no se pudo descargar: {e:#}");
                self.install = Install::Failed(e.to_string().into());
            }
        }
        cx.notify();
    }

    /// Cambia los archivos y cierra la app; la nueva se abre en cuanto ésta termina.
    fn install(&mut self, staged: Staged, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_live(cx) {
            self.install = Install::Waiting(staged);
            return;
        }
        match staged.install_and_relaunch() {
            Ok(()) => {
                log::info!("Actualización instalada: se reinicia la app");
                window.dispatch_action(Box::new(super::Quit), cx);
            }
            Err(e) => {
                log::error!("No se pudo instalar la actualización: {e:#}");
                self.install = Install::Failed(tr(
                    "No se pudieron cambiar los archivos de la app. Sigues con la versión de antes, sin cambios.",
                    "Could not replace the app files. You're still on the previous version, unchanged.",
                ).into());
            }
        }
    }

    fn finish_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Install::Waiting(staged) = std::mem::replace(&mut self.install, Install::Idle) {
            self.install(staged, window, cx);
        }
        cx.notify();
    }

    /// Simula el resultado de una consulta (los tests no usan la red).
    #[cfg(test)]
    pub fn fake_check(&mut self, release: Option<Release>, window: AnyWindowHandle, cx: &mut Context<Self>) {
        self.checked(Ok(release), Some(window), cx);
    }
}

/// Ventana con las novedades de la versión encontrada.
pub fn open(updates: &Entity<Updates>, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) || updates.read(cx).found().is_none() {
        return;
    }
    let Some(main) = updates.read(cx).main.upgrade() else { return };
    let view = cx.new(|cx| UpdateDialog {
        _subs: [cx.observe(updates, |_, _, cx| cx.notify()), cx.observe(&main, |_, _, cx| cx.notify())],
        updates: updates.clone(),
    });
    // Cacheada: la capa de diálogos se rehace con cada frame del preview.
    let body = cx.new(|_| super::measured::Measured::new(view));
    let updates = updates.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title(tr("Actualización disponible", "Update available"))
            .w(px(540.))
            // Cerrarla es arrepentirse: la app no debe reiniciarse sola después.
            .on_close({
                let updates = updates.clone();
                move |_, _, cx| updates.update(cx, |u, cx| u.dismissed(cx))
            })
            .child(super::measured::Measured::element(&body, cx))
    });
}

struct UpdateDialog {
    updates: Entity<Updates>,
    _subs: [Subscription; 2],
}

impl Render for UpdateDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let updates = self.updates.read(cx);
        let Some(release) = updates.found() else { return v_flex() };
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .child(div().text_lg().font_semibold().child(format!("Escenaria {}", release.version)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(trf!("Tienes la {}", "You have {}", Version::current())),
                    ),
            )
            .child(notes(release, cx))
            .children(self.status(cx))
            .child(self.buttons(cx))
    }
}

fn notes(release: &Release, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let text = if release.notes.is_empty() {
        tr("Esta versión no trae notas.", "This version has no notes.").to_string()
    } else {
        release.notes.clone()
    };
    div()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted.opacity(0.4))
        .child(
            div().max_h(px(NOTES_HEIGHT)).overflow_y_scrollbar().child(
                div().p_3().text_sm().child(TextView::markdown("update-notes", text).on_link_click(|url, _, _, cx| {
                    // Las notas llegan de internet: sólo páginas web, nunca programas ni archivos.
                    if url.starts_with("https://") {
                        cx.open_url(url);
                    }
                })),
            ),
        )
}

impl UpdateDialog {
    /// Aviso, progreso o error bajo las novedades.
    fn status(&self, cx: &App) -> Option<Div> {
        let updates = self.updates.read(cx);
        let line = |text: SharedString, color: Hsla| div().text_xs().text_color(color).child(text);
        match &updates.install {
            Install::Downloading(download) => {
                let percent = download.percent.load(Ordering::Relaxed);
                Some(
                    v_flex()
                        .gap_1p5()
                        .child(Progress::new("update-progress").value(percent as f32))
                        .child(line(trf!("Descargando… {percent} %", "Downloading… {percent}%").into(), cx.theme().muted_foreground)),
                )
            }
            Install::Failed(error) => Some(line(error.clone(), palette::live())),
            Install::Idle | Install::Waiting(_) if updates.is_live(cx) => Some(line(
                tr(
                    "Termina la emisión o la grabación para poder actualizar.",
                    "Finish streaming or recording to be able to update.",
                )
                .into(),
                palette::warn(),
            )),
            Install::Idle => Some(line(
                tr(
                    "La app se reiniciará. Tus escenas y ajustes se conservan.",
                    "The app will restart. Your scenes and settings are kept.",
                )
                .into(),
                cx.theme().muted_foreground,
            )),
            Install::Waiting(_) => {
                Some(line(tr("Lista para instalar.", "Ready to install.").into(), palette::ok()))
            }
        }
    }

    fn buttons(&self, cx: &App) -> Div {
        let updates = self.updates.read(cx);
        let row = h_flex().gap_2().justify_end();
        if matches!(updates.install, Install::Downloading(_)) {
            return row.child(Button::new("update-cancel").outline().label(tr("Cancelar", "Cancel")).on_click(self.on(|u, _, cx| u.cancel(cx))));
        }
        let page = updates.found().map(Release::page).unwrap_or_default();
        let failed = matches!(updates.install, Install::Failed(_));
        let waiting = matches!(updates.install, Install::Waiting(_));
        let signed = updates.found().is_some_and(|r| r.signed);
        row.child(
            Button::new("update-skip").debug_selector(|| "update-skip".into()).ghost().label(tr("Omitir esta versión", "Skip this version")).on_click(self.on(|u, window, cx| {
                u.skip(cx);
                window.close_dialog(cx);
            })),
        )
        .child(div().flex_1())
        .when(failed, |el| {
            el.child(
                Button::new("update-page")
                    .ghost()
                    .icon(IconName::ExternalLink)
                    .label(tr("Descargar a mano", "Download manually"))
                    .on_click(move |_, _, cx| cx.open_url(&page)),
            )
        })
        .child(
            Button::new("update-later").debug_selector(|| "update-later".into()).outline().label(tr("Más tarde", "Later")).on_click(|_, window, cx| window.close_dialog(cx)),
        )
        .child(
            Button::new("update-now")
                .primary()
                .label(match (signed, failed) {
                    (false, _) => tr("Abrir la descarga", "Open download page"),
                    (true, true) => tr("Reintentar", "Try again"),
                    (true, false) => tr("Actualizar y reiniciar", "Update and restart"),
                })
                .disabled(updates.is_live(cx))
                .on_click(self.on(move |u, window, cx| if waiting { u.finish_waiting(window, cx) } else { u.begin(window, cx) })),
        )
    }

    fn on(
        &self,
        f: impl Fn(&mut Updates, &mut Window, &mut Context<Updates>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let updates = self.updates.clone();
        move |_, window, cx| updates.update(cx, |u, cx| f(u, window, cx))
    }
}

/// Botón de la barra superior mientras haya una versión sin instalar ni omitir.
pub fn top_bar_button(updates: &Entity<Updates>, cx: &App) -> Option<Button> {
    let version = updates.read(cx).pending(cx)?;
    let updates = updates.clone();
    Some(
        Button::new("open-update")
            .primary()
            .xsmall()
            .label(trf!("Actualizar a {version}", "Update to {version}"))
            .tooltip(tr("Ver qué trae la versión nueva", "See what's in the new version"))
            .on_click(move |_, window, cx| open(&updates, window, cx)),
    )
}

/// Ajustes → General: resultado de la última consulta y botón para repetirla.
pub fn settings_row(updates: &Entity<Updates>, cx: &App) -> Div {
    let state = updates.read(cx);
    let text: SharedString = match &state.check {
        Check::None => trf!("Tienes la {}", "You have {}", Version::current()).into(),
        Check::Running => tr("Buscando…", "Checking…").into(),
        Check::UpToDate => trf!("Tienes la última ({})", "You have the latest ({})", Version::current()).into(),
        Check::Found(release) => trf!("Disponible la {}", "{} is available", release.version).into(),
        Check::Failed => tr("No se pudo consultar. ¿Hay conexión?", "Could not check. Are you online?").into(),
    };
    let found = state.found().is_some();
    let updates = updates.clone();
    let button = Button::new("check-updates").outline().small();
    h_flex()
        .gap_3()
        .child(if found {
            button.label(tr("Ver novedades", "See what's new")).on_click(move |_, window, cx| {
                window.close_dialog(cx);
                open(&updates, window, cx);
            })
        } else {
            button
                .label(tr("Buscar ahora", "Check now"))
                .disabled(state.check == Check::Running)
                .on_click(move |_, _, cx| updates.update(cx, |u, cx| u.look(None, cx)))
        })
        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(text))
}
