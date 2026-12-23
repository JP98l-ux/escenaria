//! Ventana «Acerca de Escenaria»: versión, copyright, licencia y enlaces.
//!
//! Son los avisos legales que pide la GPL-3.0 a una app con interfaz (sección 0,
//! «Appropriate Legal Notices»): el copyright, que no hay garantía, que se puede
//! redistribuir con esa licencia y cómo leerla. Aquí va también la atribución que
//! exigen los términos adicionales de `NOTICE.md` a quien parta de Midulive.

use crate::i18n::tr;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// El proyecto original.
const MIDULIVE_REPO: &str = "https://github.com/midudev/midulive";
/// El de esta versión (`repository` en Cargo.toml). Vacío si aún no se ha fijado.
const REPO: &str = env!("CARGO_PKG_REPOSITORY");
/// Lo exige NOTICE.md con este texto exacto: no se traduce.
const ATTRIBUTION: &str = "Based on Midulive by midudev (https://github.com/midudev/midulive)";

/// Dirección de un archivo del repositorio, para abrirlo en el navegador.
pub(super) fn repo_file_url(path: &str) -> String {
    // La licencia y sus términos son los mismos en los dos repositorios.
    let repo = if REPO.is_empty() { MIDULIVE_REPO } else { REPO };
    // `HEAD` es la rama principal del repositorio, se llame como se llame.
    format!("{repo}/blob/HEAD/{path}")
}

pub fn open(window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    window.open_dialog(cx, |dialog, _, cx| dialog.w(px(460.)).child(body(cx)));
}

fn body(cx: &App) -> Div {
    let theme = cx.theme();
    let link = |id: &'static str, label: &'static str, url: String| {
        Button::new(id).xsmall().ghost().icon(IconName::ExternalLink).label(label).on_click(move |_, _, cx| cx.open_url(&url))
    };
    v_flex()
        .gap_3()
        .items_center()
        .text_center()
        .pb_2()
        .child(
            v_flex()
                .items_center()
                .child(div().text_lg().font_semibold().child("Escenaria"))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(trf!("Versión {}", "Version {}", env!("CARGO_PKG_VERSION"))),
                ),
        )
        .child(div().text_sm().child(ATTRIBUTION))
        .child(div().text_xs().text_color(theme.muted_foreground).child(tr(
            "Versión modificada e independiente: no es la app oficial ni cuenta con el respaldo de su autor.",
            "Independent modified version: not the official app, nor endorsed by its author.",
        )))
        .child(div().text_sm().child("Copyright © 2026 Miguel Ángel Durán (midudev)"))
        .child(div().text_xs().text_color(theme.muted_foreground).child(tr(
            "Software libre: puedes redistribuirlo y modificarlo según la GNU General Public License versión 3, \
             con los términos adicionales de atribución y marca de NOTICE.md. Se ofrece SIN NINGUNA GARANTÍA.",
            "Free software: you can redistribute and modify it under the GNU General Public License version 3, \
             with the additional attribution and trademark terms in NOTICE.md. It comes with ABSOLUTELY NO WARRANTY.",
        )))
        .child(
            h_flex()
                .gap_1()
                .flex_wrap()
                .justify_center()
                .when(!REPO.is_empty(), |row| {
                    row.child(link("about-source", tr("Código fuente", "Source code"), REPO.into()))
                })
                .child(link("about-original", tr("Proyecto original", "Original project"), MIDULIVE_REPO.into()))
                .child(link("about-license", tr("Licencia", "License"), repo_file_url("LICENSE")))
                .child(link("about-notice", tr("Términos adicionales", "Additional terms"), repo_file_url("NOTICE.md")))
                .child(link(
                    "about-third-party",
                    tr("Licencias de terceros", "Third-party licenses"),
                    repo_file_url("THIRD_PARTY_LICENSES.md"),
                )),
        )
}
