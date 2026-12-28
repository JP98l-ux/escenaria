//! Clave y firma de las actualizaciones (sólo para quien publica la app).
//!
//!   cargo run --release --example sign_update -- new-key <clave> <pública>
//!   cargo run --release --example sign_update -- sign <clave> <pública> <versión> <zip>
//!
//! `new-key` nunca sobrescribe una clave: perderla obliga a todos los usuarios a
//! actualizar una vez a mano. `sign` escribe `<zip>.sig` y comprueba que vale
//! para la clave pública que lleva la app.

#[path = "../src/update/signature.rs"]
mod signature;

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use std::io::Write as _;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["new-key", key, public] => new_key(key, public),
        ["sign", key, public, version, zip] => sign(key, public, version, zip),
        _ => Err("uso: new-key <clave> <pública> | sign <clave> <pública> <versión> <zip>".into()),
    };
    if let Err(e) = result {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

fn new_key(path: &str, public: &str) -> Result<(), String> {
    let key = Ed25519KeyPair::generate().map_err(|e| e.to_string())?;
    let document = key.to_pkcs8().map_err(|e| e.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(document.as_ref()))
        .map_err(|e| format!("{path}: {e}"))?;
    let text = format!("{}\n", signature::to_hex(key.public_key().as_ref()));
    std::fs::write(public, text).map_err(|e| format!("{public}: {e}"))?;
    println!("Clave privada: {path}\nClave pública: {public}");
    Ok(())
}

fn sign(key: &str, public: &str, version: &str, zip: &str) -> Result<(), String> {
    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    let key = Ed25519KeyPair::from_pkcs8(&read(key)?).map_err(|e| format!("clave no válida: {e}"))?;
    let public = String::from_utf8(read(public)?).map_err(|e| e.to_string())?;
    let package = read(zip)?;
    let signed = signature::to_hex(key.sign(&signature::message(version, &package)).as_ref());
    if !signature::is_valid(&public, &signed, version, &package) {
        return Err("la clave privada no es la pareja de la clave pública de la app".into());
    }
    let path = format!("{zip}.sig");
    std::fs::write(&path, signed).map_err(|e| format!("{path}: {e}"))?;
    println!("Firma: {path}");
    Ok(())
}
