//! Lee el zip de una actualización: una carpeta con los archivos de la app, sin
//! subcarpetas. Sólo se llama con zips cuya firma ya se comprobó; aun así, un
//! nombre que pudiera salir de la carpeta o un tamaño absurdo se rechazan.

use anyhow::{Context, Result, bail};
use std::io::Read as _;

/// Nombre del ejecutable dentro del zip.
pub const EXECUTABLE: &str = "escenaria.exe";
const MAX_FILES: usize = 64;
/// Tamaño máximo de todos los archivos ya descomprimidos.
const MAX_UNPACKED: usize = 256 * 1024 * 1024;

const END_SIGNATURE: u32 = 0x0605_4b50;
const END_LEN: usize = 22;
const ENTRY_SIGNATURE: u32 = 0x0201_4b50;
const ENTRY_LEN: usize = 46;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const LOCAL_LEN: usize = 30;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

#[derive(Debug, PartialEq)]
pub struct File {
    pub name: String,
    pub data: Vec<u8>,
}

pub fn read(zip: &[u8]) -> Result<Vec<File>> {
    let (count, mut at) = directory(zip)?;
    if count > MAX_FILES {
        bail!("el zip tiene demasiados archivos ({count})");
    }
    let mut files: Vec<File> = Vec::new();
    let mut unpacked = 0usize;
    for _ in 0..count {
        let entry = Entry::read(zip, at)?;
        at = entry.next;
        let Some(name) = file_name(&entry.path)? else { continue };
        unpacked = unpacked.saturating_add(entry.size);
        if unpacked > MAX_UNPACKED {
            bail!("el zip ocupa demasiado descomprimido");
        }
        if files.iter().any(|f| f.name.eq_ignore_ascii_case(&name)) {
            bail!("archivo repetido en el zip: {name}");
        }
        files.push(File { data: entry.unpack(zip)?, name });
    }
    if !files.iter().any(|f| f.name == EXECUTABLE) {
        bail!("el zip no trae {EXECUTABLE}");
    }
    Ok(files)
}

/// Número de entradas y posición del directorio central.
fn directory(zip: &[u8]) -> Result<(usize, usize)> {
    // El registro final sólo puede ir seguido de un comentario (64 KB como mucho).
    let last = zip.len().checked_sub(END_LEN).context("zip incompleto")?;
    let end = (last.saturating_sub(usize::from(u16::MAX))..=last)
        .rev()
        .find(|&at| u32_at(zip, at).is_ok_and(|s| s == END_SIGNATURE))
        .context("zip sin directorio")?;
    Ok((usize::from(u16_at(zip, end + 10)?), u32_at(zip, end + 16)? as usize))
}

struct Entry {
    path: String,
    method: u16,
    packed: usize,
    size: usize,
    local: usize,
    next: usize,
}

impl Entry {
    fn read(zip: &[u8], at: usize) -> Result<Self> {
        if u32_at(zip, at)? != ENTRY_SIGNATURE {
            bail!("directorio del zip dañado");
        }
        let name_len = usize::from(u16_at(zip, at + 28)?);
        let extra = usize::from(u16_at(zip, at + 30)?) + usize::from(u16_at(zip, at + 32)?);
        let name = slice(zip, at + ENTRY_LEN, name_len)?;
        Ok(Self {
            path: std::str::from_utf8(name).context("nombre no válido en el zip")?.to_string(),
            method: u16_at(zip, at + 10)?,
            packed: u32_at(zip, at + 20)? as usize,
            size: u32_at(zip, at + 24)? as usize,
            local: u32_at(zip, at + 42)? as usize,
            next: at + ENTRY_LEN + name_len + extra,
        })
    }

    fn unpack(&self, zip: &[u8]) -> Result<Vec<u8>> {
        if u32_at(zip, self.local)? != LOCAL_SIGNATURE {
            bail!("entrada del zip dañada: {}", self.path);
        }
        let skip = usize::from(u16_at(zip, self.local + 26)?) + usize::from(u16_at(zip, self.local + 28)?);
        let packed = slice(zip, self.local + LOCAL_LEN + skip, self.packed)?;
        let data = match self.method {
            STORED => packed.to_vec(),
            DEFLATED => {
                let mut data = Vec::with_capacity(self.size);
                // Un byte de más: si el contenido no cabe en lo declarado, se nota.
                flate2::read::DeflateDecoder::new(packed).take(self.size as u64 + 1).read_to_end(&mut data)?;
                data
            }
            other => bail!("compresión del zip no admitida ({other})"),
        };
        if data.len() != self.size {
            bail!("tamaño incorrecto en el zip: {}", self.path);
        }
        Ok(data)
    }
}

/// Nombre del archivo sin su carpeta; `None` si la entrada es una carpeta.
/// `Compress-Archive` de Windows separa con `\` y el resto con `/`.
fn file_name(path: &str) -> Result<Option<String>> {
    let parts: Vec<&str> = path.split(['/', '\\']).collect();
    let safe = |part: &str| {
        !part.starts_with('.')
            && !part.ends_with('.')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    match parts.as_slice() {
        [folder, ""] if safe(folder) => Ok(None),
        [folder, name] if safe(folder) && !folder.is_empty() && safe(name) => Ok(Some(name.to_string())),
        _ => bail!("ruta no admitida en el zip: {path}"),
    }
}

fn slice(data: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    at.checked_add(len).and_then(|end| data.get(at..end)).context("zip incompleto")
}

fn u16_at(data: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(slice(data, at, 2)?.try_into()?))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(slice(data, at, 4)?.try_into()?))
}

/// Crea un zip mínimo con esas rutas (para las pruebas).
#[cfg(test)]
pub fn write(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write as _;
    let (mut zip, mut directory) = (Vec::new(), Vec::new());
    for (path, data) in files {
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        let packed = encoder.finish().unwrap();
        let local = zip.len() as u32;
        // Desde la versión necesaria hasta la longitud del campo extra: igual en los dos registros.
        let mut common = Vec::new();
        for v in [20u16, 0, DEFLATED, 0, 0] {
            common.extend(v.to_le_bytes());
        }
        for v in [0u32, packed.len() as u32, data.len() as u32] {
            common.extend(v.to_le_bytes());
        }
        common.extend((path.len() as u16).to_le_bytes());
        common.extend(0u16.to_le_bytes());
        zip.extend(LOCAL_SIGNATURE.to_le_bytes());
        zip.extend(&common);
        zip.extend(path.as_bytes());
        zip.extend(&packed);
        directory.extend(ENTRY_SIGNATURE.to_le_bytes());
        directory.extend(20u16.to_le_bytes());
        directory.extend(&common);
        directory.extend([0u8; 10]);
        directory.extend(local.to_le_bytes());
        directory.extend(path.as_bytes());
    }
    let at = zip.len() as u32;
    zip.extend(&directory);
    zip.extend(END_SIGNATURE.to_le_bytes());
    zip.extend([0u8; 4]);
    for _ in 0..2 {
        zip.extend((files.len() as u16).to_le_bytes());
    }
    zip.extend((directory.len() as u32).to_le_bytes());
    zip.extend(at.to_le_bytes());
    zip.extend(0u16.to_le_bytes());
    zip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_files_of_the_app_folder() {
        let big = vec![7u8; 100_000];
        let zip = write(&[("Escenaria\\escenaria.exe", &big), ("Escenaria/", b""), ("Escenaria/LICENSE", b"GPL")]);
        let files = read(&zip).unwrap();
        assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), [EXECUTABLE, "LICENSE"]);
        assert_eq!(files[0].data, big);
        assert_eq!(files[1].data, b"GPL");
    }

    #[test]
    fn rejects_paths_that_leave_the_folder() {
        for path in ["../escenaria.exe", "Escenaria/../x.exe", "C:\\x\\y.exe", "/escenaria.exe", "a/b/c.exe", "x.exe", "E/a:b", "E/..", "E/x."] {
            let zip = write(&[("Escenaria/escenaria.exe", b"x"), (path, b"x")]);
            assert!(read(&zip).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_damaged_or_incomplete_zips() {
        let zip = write(&[("Escenaria/escenaria.exe", b"hola")]);
        for len in 0..zip.len() {
            assert!(read(&zip[..len]).is_err(), "cortado en {len}");
        }
        assert!(read(&write(&[("Escenaria/otra.exe", b"x")])).is_err(), "sin la app");
        assert!(read(&write(&[("E/escenaria.exe", b"x"), ("E/Escenaria.EXE", b"y")])).is_err(), "repetido");
    }
}
