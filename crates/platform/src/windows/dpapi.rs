//! Cifrado de secretos en reposo con DPAPI: sólo el mismo usuario de Windows
//! en el mismo equipo puede descifrarlos.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

/// Cifra `plain` para el usuario actual.
pub fn protect(plain: &[u8]) -> windows::core::Result<Vec<u8>> {
    let input = blob_of(plain);
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` apunta a `plain`, vivo durante la llamada, que no lo
    // modifica; `output` es una salida local que libera `take_blob`.
    unsafe { CryptProtectData(&input, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }?;
    Ok(take_blob(output))
}

/// Descifra lo que cifró `protect` (mismo usuario y equipo).
pub fn unprotect(sealed: &[u8]) -> windows::core::Result<Vec<u8>> {
    let input = blob_of(sealed);
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: como en `protect`.
    unsafe { CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output) }?;
    Ok(take_blob(output))
}

/// DPAPI sólo lee la entrada, pero la estructura pide un puntero mutable.
fn blob_of(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr().cast_mut() }
}

/// Copia el resultado de DPAPI y libera su memoria (reservada con `LocalAlloc`).
fn take_blob(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if blob.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: DPAPI ha escrito `cbData` bytes en `pbData`.
    let bytes = unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec();
    // SAFETY: `pbData` lo reservó DPAPI con `LocalAlloc` y no se usa después.
    unsafe { LocalFree(Some(HLOCAL(blob.pbData.cast()))) };
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_hides_the_plain_text() {
        let sealed = protect(b"live_123_secret").unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(unprotect(&sealed).unwrap(), b"live_123_secret");
    }

    #[test]
    fn rejects_tampered_data() {
        let mut sealed = protect(b"token").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0xff;
        assert!(unprotect(&sealed).is_err());
        assert!(unprotect(b"basura").is_err());
    }
}
