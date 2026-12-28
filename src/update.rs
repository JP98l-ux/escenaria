//! Actualizaciones: consulta el último Release publicado, descarga su zip,
//! comprueba que está firmado por quien publica la app y lo instala. Nada de
//! esto se hace sin que el usuario lo pida, salvo la consulta (se puede quitar
//! en Ajustes → General).

mod install;
mod package;
mod signature;

pub use install::{AFTER_UPDATE, Staged, can_write, finish};

use crate::i18n::tr;
use crate::twitch::http;
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const GITHUB: &str = "https://github.com/";
/// Clave pública de quien publica los Releases (la privada nunca va en el repositorio).
const PUBLIC_KEY: &str = include_str!("../resources/update-key.pub");
/// El zip ocupa unos 12 MB.
const MAX_PACKAGE: usize = 128 * 1024 * 1024;
const MAX_NOTES_CHARS: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("la versión de Cargo.toml es X.Y.Z")
    }

    /// `X.Y.Z`, sólo cifras: acaba en una dirección y en un nombre de archivo.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self(version))
    }
}

#[cfg(test)]
impl std::str::FromStr for Version {
    type Err = ();
    fn from_str(text: &str) -> Result<Self, ()> {
        Self::parse(text).ok_or(())
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// Una versión publicada más nueva que ésta.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    /// Novedades, en Markdown.
    pub notes: String,
    /// Trae el zip y su firma. Si no, sólo se puede descargar a mano.
    pub signed: bool,
}

impl Release {
    /// Página del Release, para descargarlo a mano.
    pub fn page(&self) -> String {
        format!("{REPO}/releases/tag/v{}", self.version)
    }
}

/// La última versión publicada, si es más nueva que ésta.
pub fn check() -> Result<Option<Release>> {
    let release = parse_release(&source::latest()?)?;
    Ok(release.filter(|r| r.version > Version::current()))
}

fn parse_release(json: &[u8]) -> Result<Option<Release>> {
    #[derive(Deserialize)]
    struct Asset {
        name: String,
    }
    #[derive(Deserialize)]
    struct Latest {
        tag_name: String,
        body: Option<String>,
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        prerelease: bool,
        #[serde(default)]
        assets: Vec<Asset>,
    }
    let latest: Latest = serde_json::from_slice(json).context(tr("Respuesta inesperada de GitHub", "Unexpected response from GitHub"))?;
    // Una etiqueta que no sea vX.Y.Z no es una versión de la app.
    let Some(version) = latest.tag_name.strip_prefix('v').and_then(Version::parse) else { return Ok(None) };
    if latest.draft || latest.prerelease {
        return Ok(None);
    }
    let zip = package_name(version);
    let signed = [zip.clone(), signature_name(&zip)].iter().all(|name| latest.assets.iter().any(|a| a.name == *name));
    Ok(Some(Release { version, notes: whats_new(&latest.body.unwrap_or_default()), signed }))
}

/// Las novedades: las notas sin los pasos de instalación, que aquí sobran, y
/// con las imágenes como enlaces (no se descarga nada al leerlas).
fn whats_new(body: &str) -> String {
    let lines = body.lines().take_while(|line| {
        let title = line.trim_start_matches('#').trim().to_lowercase();
        let heading = line.starts_with('#');
        !(heading && (title.starts_with("instala") || title.starts_with("install")))
    });
    let text = lines.collect::<Vec<_>>().join("\n").replace("![", "[");
    text.trim().chars().take(MAX_NOTES_CHARS).collect()
}

fn package_name(version: Version) -> String {
    format!("Escenaria-{version}-windows-x64.zip")
}

fn signature_name(package: &str) -> String {
    format!("{package}.sig")
}

/// Descarga la versión, comprueba su firma y la deja lista para instalar.
/// `progress` recibe el porcentaje y devuelve `false` para cancelar.
pub fn download(version: Version, progress: &dyn Fn(u32) -> bool) -> Result<Staged> {
    let name = package_name(version);
    let signature = source::asset(version, &signature_name(&name), &|_| true)?;
    let zip = source::asset(version, &name, progress)?;
    let signature = std::str::from_utf8(&signature).unwrap_or_default();
    if !signature::is_valid(PUBLIC_KEY, signature, &version.to_string(), &zip) {
        bail!("{}", tr(
            "La firma no es válida: la descarga está dañada o no es de quien publica Escenaria. No se ha instalado nada.",
            "Invalid signature: the download is damaged or isn't from Escenaria's publisher. Nothing was installed.",
        ));
    }
    let staged = package::read(&zip).and_then(install::stage);
    staged.map_err(|e| {
        log::error!("Actualización: no se pudo preparar la {version}: {e:#}");
        anyhow!(tr("No se pudo preparar la versión nueva", "Could not prepare the new version"))
    })
}

/// De dónde salen los Releases.
mod source {
    use super::*;

    /// Sólo en depuración: carpeta con `latest.json` y los archivos de un
    /// Release, para probar la actualización sin publicar nada.
    #[cfg(debug_assertions)]
    fn test_file(name: &str) -> Option<Result<Vec<u8>>> {
        let folder = std::env::var_os("ESCENARIA_UPDATE_DIR")?;
        Some(std::fs::read(std::path::Path::new(&folder).join(name)).with_context(|| name.to_string()))
    }

    #[cfg(not(debug_assertions))]
    fn test_file(_name: &str) -> Option<Result<Vec<u8>>> {
        None
    }

    pub fn latest() -> Result<Vec<u8>> {
        if let Some(file) = test_file("latest.json") {
            return file;
        }
        let repo = REPO.strip_prefix(GITHUB).context("el repositorio no está en GitHub")?;
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let response = http::request("GET", &url, &[], http::Body::None)?;
        if !response.ok() {
            bail!("{}", trf!("GitHub respondió {}", "GitHub answered {}", response.status));
        }
        Ok(response.body)
    }

    pub fn asset(version: Version, name: &str, progress: &dyn Fn(u32) -> bool) -> Result<Vec<u8>> {
        if let Some(file) = test_file(name) {
            return file;
        }
        let url = format!("{REPO}/releases/download/v{version}/{name}");
        http::download_large(&url, &http::Limits { max: MAX_PACKAGE, allowed_host, progress })
    }

    /// GitHub redirige las descargas a sus servidores de archivos.
    pub fn allowed_host(host: &str) -> bool {
        host == "github.com" || host.ends_with(".githubusercontent.com")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};

    #[test]
    fn versions_compare_by_number() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("0.10.0") > v("0.9.9") && v("1.0.0") > v("0.99.99"));
        assert_eq!(v("0.4.0").to_string(), "0.4.0");
        for bad in ["", "1", "1.2", "1.2.3.4", "1.2.x", "+1.2.3", "1.2.3-beta", "1.2.3/..", " 1.2.3"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_release_needs_the_zip_and_its_signature() {
        let json = |assets: &str| format!(r###"{{"tag_name":"v9.1.0","body":"## Novedades\r\n\r\n- Algo ![x](y)\r\n\r\n## Instalación\r\n1. Nada","assets":[{assets}]}}"###);
        let zip = r#"{"name":"Escenaria-9.1.0-windows-x64.zip"}"#;
        let sig = r#"{"name":"Escenaria-9.1.0-windows-x64.zip.sig"}"#;
        let release = parse_release(json(&format!("{zip},{sig}")).as_bytes()).unwrap().unwrap();
        assert!(release.signed);
        assert_eq!(release.notes, "## Novedades\n\n- Algo [x](y)");
        assert!(!parse_release(json(zip).as_bytes()).unwrap().unwrap().signed);
        for other in [r#"{"tag_name":"beta","body":null}"#, r#"{"tag_name":"v9.0.0","body":null,"prerelease":true}"#] {
            assert_eq!(parse_release(other.as_bytes()).unwrap(), None);
        }
        assert!(parse_release(b"<html>").is_err());
    }

    #[test]
    fn only_the_publisher_can_sign_an_update() {
        let sign = |key: &Ed25519KeyPair, version, zip: &[u8]| signature::to_hex(key.sign(&signature::message(version, zip)).as_ref());
        let (key, other) = (Ed25519KeyPair::generate().unwrap(), Ed25519KeyPair::generate().unwrap());
        let public = signature::to_hex(key.public_key().as_ref());
        let good = sign(&key, "0.4.1", b"zip");
        assert!(signature::is_valid(&public, &good, "0.4.1", b"zip"));
        assert!(!signature::is_valid(&public, &good, "0.4.2", b"zip"), "otra versión");
        assert!(!signature::is_valid(&public, &good, "0.4.1", b"zap"), "otro zip");
        assert!(!signature::is_valid(&public, &sign(&other, "0.4.1", b"zip"), "0.4.1", b"zip"), "otra clave");
        for bad in ["", "zz", "abc", "ñ", &good[..64]] {
            assert!(!signature::is_valid(&public, bad, "0.4.1", b"zip"), "{bad}");
        }
    }

    #[test]
    fn the_embedded_key_is_an_ed25519_key() {
        let key = PUBLIC_KEY.trim();
        assert!(key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn downloads_stay_on_github() {
        assert!(source::allowed_host("github.com") && source::allowed_host("release-assets.githubusercontent.com"));
        for host in ["evil.com", "github.com.evil.com", "xgithubusercontent.com", "githubusercontent.com.evil.com"] {
            assert!(!source::allowed_host(host), "{host}");
        }
    }

    /// `cargo test -- --ignored latest_release` (necesita red).
    #[test]
    #[ignore]
    fn latest_release_is_read_from_github() {
        let release = parse_release(&source::latest().unwrap()).unwrap().unwrap();
        println!("{} firmada={}\n{}", release.version, release.signed, release.notes);
        let name = format!("{}.sha256", package_name(release.version));
        let sum = source::asset(release.version, &name, &|_| true).unwrap();
        println!("{}", String::from_utf8_lossy(&sum));
        let last = std::cell::Cell::new(0);
        let zip = source::asset(release.version, &package_name(release.version), &|p| {
            last.set(p);
            true
        }).unwrap();
        assert_eq!(last.get(), 100);
        assert!(package::read(&zip).unwrap().len() >= 6);
        assert!(source::asset(release.version, &package_name(release.version), &|_| false).is_err(), "cancelada");
    }
}
