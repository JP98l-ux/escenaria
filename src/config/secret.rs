//! Campos secretos de la configuración (claves de emisión, tokens OAuth).
//!
//! Se guardan cifrados con DPAPI como `dpapi:<hex>`: el archivo
//! sólo sirve al mismo usuario en el mismo equipo.
//!
//! Al leer se aceptan valores sin cifrar (configuraciones anteriores); se
//! cifran la próxima vez que se guarda. Un valor cifrado que no se puede
//! descifrar (otro usuario, otro equipo, archivo dañado) se lee vacío: la
//! clave hay que volver a pegarla, pero el resto de la configuración carga.

use serde::{Deserialize, Deserializer, Serializer};

const PREFIX: &str = "dpapi:";

pub fn serialize<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&seal(value).map_err(serde::ser::Error::custom)?)
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let stored = String::deserialize(deserializer)?;
    Ok(open(&stored).unwrap_or_else(|e| {
        // Nunca el valor: sólo que no se pudo descifrar y por qué.
        log::warn!("Un secreto de la configuración no se pudo descifrar ({e}); se deja vacío");
        String::new()
    }))
}

/// Algún secreto del JSON guardado no se puede descifrar aquí: al cargarlo
/// quedará vacío y el siguiente guardado lo perdería.
pub fn any_unreadable(saved: &serde_json::Value) -> bool {
    use serde_json::Value;
    match saved {
        Value::String(text) => open(text).is_err(),
        Value::Array(items) => items.iter().any(any_unreadable),
        Value::Object(fields) => fields.values().any(any_unreadable),
        _ => false,
    }
}

/// El texto que se escribe en el archivo. Vacío se queda vacío (nada que proteger).
fn seal(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(value.to_string());
    }
    protect(value.as_bytes()).map(|sealed| format!("{PREFIX}{}", to_hex(&sealed)))
}

/// El secreto a partir de lo guardado: descifra `dpapi:…`, el resto tal cual.
fn open(stored: &str) -> Result<String, String> {
    let Some(hex) = stored.strip_prefix(PREFIX) else { return Ok(stored.to_string()) };
    let sealed = from_hex(hex).ok_or("hexadecimal no válido")?;
    String::from_utf8(unprotect(&sealed)?).map_err(|_| "no es UTF-8".to_string())
}

fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    platform::dpapi::protect(plain).map_err(|e| format!("DPAPI: {e}"))
}

fn unprotect(sealed: &[u8]) -> Result<Vec<u8>, String> {
    platform::dpapi::unprotect(sealed).map_err(|e| format!("DPAPI: {e}"))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_rejects_bad_input() {
        assert_eq!(to_hex(&[0, 0xab, 0x10]), "00ab10");
        assert_eq!(from_hex("00ab10"), Some(vec![0, 0xab, 0x10]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex("é1"), None);
    }

    #[test]
    fn plain_values_from_older_configs_load_as_is() {
        assert_eq!(open("live_abc").unwrap(), "live_abc");
        assert_eq!(open("").unwrap(), "");
    }

    #[test]
    fn empty_values_stay_empty() {
        assert_eq!(seal("").unwrap(), "");
    }

    #[test]
    fn corrupt_sealed_values_fail() {
        assert!(open("dpapi:zz").is_err());
        assert!(open("dpapi:00ff").is_err());
    }

    #[test]
    fn sealed_values_hide_the_secret_and_round_trip() {
        let stored = seal("live_123_secret").unwrap();
        assert!(stored.starts_with(PREFIX) && !stored.contains("secret"), "{stored}");
        assert_eq!(open(&stored).unwrap(), "live_123_secret");
    }

}
