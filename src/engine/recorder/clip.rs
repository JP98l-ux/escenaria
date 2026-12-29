//! Escribe un clip (los últimos segundos, ver `engine::replay`) en un MP4.

use super::{Container as _, Mp4Writer, Rebase, free_gb_if_low, unique_path};
use crate::engine::flv::{MediaPacket, StreamInfo};
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

/// Paquetes de un clip: sus cabeceras y, desde un fotograma clave, el resto.
pub struct Clip {
    pub info: StreamInfo,
    pub packets: Vec<MediaPacket>,
}

/// Guarda `clip` en `dir`. Si falla no deja un archivo a medias.
pub fn save_clip(dir: &Path, clip: &Clip) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| trf!("No se pudo crear la carpeta {}", "Could not create the folder {}", dir.display()))?;
    if let Some(gb) = free_gb_if_low(dir) {
        bail!("{}", trf!("Queda poco espacio en el disco ({gb:.1} GB)", "Low disk space ({gb:.1} GB)"));
    }
    let path = unique_path(dir, "Clip", "mp4");
    let file = File::create(&path).with_context(|| trf!("No se pudo crear {}", "Could not create {}", path.display()))?;
    if let Err(e) = write(BufWriter::with_capacity(1 << 20, file), clip) {
        if let Err(cleanup) = std::fs::remove_file(&path) {
            log::warn!("No se pudo borrar el clip incompleto: {cleanup}");
        }
        return Err(e).with_context(|| trf!("No se pudo escribir {}", "Could not write {}", path.display()));
    }
    Ok(path)
}

fn write(writer: BufWriter<File>, clip: &Clip) -> std::io::Result<()> {
    let mut container = Mp4Writer::new(writer, &clip.info)?;
    let mut rebase = Rebase::default();
    for pkt in &clip.packets {
        rebase.feed(pkt, &mut container)?;
    }
    container.finish()
}
