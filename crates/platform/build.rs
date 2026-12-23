//! En Windows, copia `WebView2Loader.dll` (redistribuible de Microsoft que trae
//! `webview2-com-sys`) junto a los ejecutables: `platform::web` sólo lo busca
//! en la carpeta del ejecutable, nunca en la actual ni en el PATH.
//!
//! Si no se encuentra, avisa y sigue: la app compila y funciona sin fuentes de
//! navegador.

use std::path::{Path, PathBuf};

const LOADER: &str = "WebView2Loader.dll";
/// Debe coincidir con la versión fijada de `webview2-com` en Cargo.toml.
const SYS_CRATE: &str = "webview2-com-sys-0.39.1";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => return,
    };
    let Some(source) = find_loader(arch) else {
        println!("cargo:warning=No se encontró {LOADER} de {SYS_CRATE}: las fuentes de navegador no funcionarán");
        return;
    };
    let Some(profile_dir) = std::env::var_os("OUT_DIR").and_then(|out| profile_dir(Path::new(&out))) else { return };
    for dir in [profile_dir.clone(), profile_dir.join("deps"), profile_dir.join("examples")] {
        if dir.is_dir()
            && let Err(e) = std::fs::copy(&source, dir.join(LOADER))
        {
            println!("cargo:warning=No se pudo copiar {LOADER} a {}: {e}", dir.display());
        }
    }
}

/// `<CARGO_HOME>/registry/src/<índice>/webview2-com-sys-…/<arch>/WebView2Loader.dll`.
fn find_loader(arch: &str) -> Option<PathBuf> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".cargo")))?;
    std::fs::read_dir(cargo_home.join("registry").join("src"))
        .ok()?
        .flatten()
        .map(|index| index.path().join(SYS_CRATE).join(arch).join(LOADER))
        .find(|path| path.is_file())
}

/// `<target>/<perfil>` a partir de `OUT_DIR`, que según la versión de Cargo es
/// `<perfil>/build/<paquete>-<hash>/out` o `<perfil>/build/<paquete>/<hash>/out`.
fn profile_dir(out_dir: &Path) -> Option<PathBuf> {
    out_dir.ancestors().find(|dir| dir.file_name().is_some_and(|name| name == "build"))?.parent().map(Path::to_path_buf)
}
