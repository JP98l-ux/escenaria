//! Firma de las actualizaciones (Ed25519). La comparten la app, que la
//! comprueba, y `examples/sign_update.rs`, que la crea al empaquetar.
//!
//! La firma cubre también la versión: un zip antiguo, aunque esté bien firmado,
//! no se puede hacer pasar por uno nuevo.

use sha2::{Digest as _, Sha256};

/// Prefijo de lo firmado: la clave no sirve para firmar otra cosa por error.
const CONTEXT: &str = "escenaria-update-v1";

/// Lo que se firma para el zip `package` de `version`.
pub fn message(version: &str, package: &[u8]) -> Vec<u8> {
    format!("{CONTEXT}\n{version}\n{}\n", to_hex(&Sha256::digest(package))).into_bytes()
}

/// ¿`signature` (hexadecimal) es de la clave `public_key` para ese zip y esa versión?
pub fn is_valid(public_key: &str, signature: &str, version: &str, package: &[u8]) -> bool {
    let (Some(key), Some(signature)) = (from_hex(public_key), from_hex(signature)) else { return false };
    aws_lc_rs::signature::UnparsedPublicKey::new(&aws_lc_rs::signature::ED25519, key)
        .verify(&message(version, package), &signature)
        .is_ok()
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.is_empty() || !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}
