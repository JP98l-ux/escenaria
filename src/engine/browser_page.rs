//! Piezas de las fuentes de navegador que no
//! dependen de WebView2: CSS inyectado, registro sin claves y comparación de frames.

use super::sys::PixelBuffer;

/// Sólo el servidor de una URL: las de los overlays llevan su clave en la ruta
/// o en los parámetros, y el registro no debe guardarla.
pub fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// JavaScript que añade `css` a la página como hoja de estilos.
pub fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);}})();"
    )
}

/// ¿Los dos buffers (BGRA del mismo pool) tienen los mismos píxeles?
pub fn same_pixels(a: &PixelBuffer, b: &PixelBuffer, (w, h): (usize, usize)) -> bool {
    if a == b {
        return true;
    }
    let (Some(lock_a), Some(lock_b)) = (a.lock_read(), b.lock_read()) else { return false };
    let (Some(pa), Some(pb)) = (lock_a.plane(0), lock_b.plane(0)) else { return false };
    let row = w * 4;
    pa.stride >= row
        && pb.stride >= row
        && (0..h).all(|y| {
            let (ra, rb) = (pa.row(y, row), pb.row(y, row));
            ra.len() == row && ra == rb
        })
}

#[cfg(test)]
mod tests {
    use super::{css_script, host_of};

    #[test]
    fn logs_never_keep_an_overlay_key() {
        assert_eq!(host_of("https://streamlabs.com/alert-box/v3/SECRET?x=1"), "streamlabs.com");
        assert_eq!(host_of("file:///Users/me/chat.html"), "");
        assert_eq!(host_of("localhost:3000/overlay#k"), "localhost:3000");
    }

    #[test]
    fn css_is_escaped_as_a_js_string() {
        let js = css_script("body { content: \"</style>\" }\n");
        assert!(js.contains(r#"s.textContent="body { content: \"</style>\" }\n""#), "{js}");
    }
}
