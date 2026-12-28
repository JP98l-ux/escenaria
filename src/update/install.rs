//! Cambia los archivos de la app por los de la versión nueva y la vuelve a abrir.
//!
//! Windows no deja sobrescribir un ejecutable en uso, pero sí renombrarlo: los
//! archivos viejos se apartan a una carpeta de trabajo, dentro de la de la app
//! (mismo disco: cada cambio es un renombrado), y los nuevos ocupan su sitio. Si
//! algo falla a medias, se deshace. La app nueva borra los viejos al abrirse.

use super::package::{EXECUTABLE, File};
use anyhow::{Context, Result};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Con este argumento, la app espera a que se cierre la que la abrió.
pub const AFTER_UPDATE: &str = "--after-update";
/// Carpeta de trabajo dentro de la de la app.
const WORK_FOLDER: &str = ".escenaria-update";
const EXIT_WAIT: Duration = Duration::from_secs(20);
const CLEANUP_TRIES: u32 = 20;
const CLEANUP_PAUSE: Duration = Duration::from_millis(500);

/// Versión nueva ya escrita en el disco, a falta de ponerla en su sitio.
#[derive(Debug)]
pub struct Staged {
    folder: PathBuf,
    names: Vec<String>,
    executable: PathBuf,
}

/// ¿Se pueden cambiar los archivos de la app sin permisos de administrador?
pub fn can_write() -> bool {
    let Ok(executable) = std::env::current_exe() else { return false };
    executable.parent().is_some_and(|folder| tempfile::tempfile_in(folder).is_ok())
}

/// Escribe los archivos nuevos en la carpeta de trabajo. La app no cambia todavía.
pub fn stage(files: Vec<File>) -> Result<Staged> {
    stage_for(files, std::env::current_exe().context("sin ruta de la app")?)
}

fn stage_for(files: Vec<File>, executable: PathBuf) -> Result<Staged> {
    let folder = executable.parent().context("sin carpeta de la app")?.to_path_buf();
    let own_name = executable.file_name().and_then(|n| n.to_str()).context("nombre de la app no válido")?.to_string();
    let work = folder.join(WORK_FOLDER);
    if work.exists() {
        std::fs::remove_dir_all(&work).context("no se pudo vaciar la carpeta de trabajo")?;
    }
    let new = work.join("new");
    std::fs::create_dir_all(&new).context("no se pudo crear la carpeta de trabajo")?;
    std::fs::create_dir(work.join("old"))?;
    let mut names = Vec::with_capacity(files.len());
    for file in files {
        // Quien haya cambiado el nombre al ejecutable lo conserva (y sus accesos directos).
        let name = if file.name == EXECUTABLE { own_name.clone() } else { file.name };
        std::fs::write(new.join(&name), &file.data).with_context(|| format!("no se pudo escribir {name}"))?;
        names.push(name);
    }
    Ok(Staged { folder, names, executable })
}

impl Staged {
    /// Pone los archivos nuevos y abre la app nueva, que espera a que ésta se
    /// cierre. Si algo falla, todo queda como estaba.
    pub fn install_and_relaunch(&self) -> Result<()> {
        self.swap()?;
        if let Err(e) = relaunch(&self.executable) {
            self.undo(&self.names);
            return Err(e);
        }
        Ok(())
    }

    fn swap(&self) -> Result<()> {
        for (done, name) in self.names.iter().enumerate() {
            if let Err(e) = self.replace(name) {
                self.undo(&self.names[..done]);
                return Err(e).with_context(|| format!("no se pudo cambiar {name}"));
            }
        }
        Ok(())
    }

    fn replace(&self, name: &str) -> std::io::Result<()> {
        let (current, new, old) = self.paths(name);
        let existed = current.exists();
        if existed {
            std::fs::rename(&current, &old)?;
        }
        std::fs::rename(&new, &current).inspect_err(|_| {
            if existed {
                restore(&old, &current);
            }
        })
    }

    /// Devuelve a su sitio los archivos anteriores de `names`.
    fn undo(&self, names: &[String]) {
        for name in names.iter().rev() {
            let (current, new, old) = self.paths(name);
            restore(&current, &new);
            if old.exists() {
                restore(&old, &current);
            }
        }
    }

    /// Dónde está el archivo en uso, el nuevo y el apartado.
    fn paths(&self, name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let work = self.folder.join(WORK_FOLDER);
        (self.folder.join(name), work.join("new").join(name), work.join("old").join(name))
    }
}

fn restore(from: &Path, to: &Path) {
    if let Err(e) = std::fs::rename(from, to) {
        log::error!("Actualización: no se pudo devolver {} a su sitio: {e}", to.display());
    }
}

/// Abre la app nueva con una tubería que nadie escribe: se cierra sola cuando
/// termina este proceso, y así la nueva sabe que ya puede leer la configuración.
fn relaunch(executable: &Path) -> Result<()> {
    let mut child = Command::new(executable)
        .arg(AFTER_UPDATE)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("no se pudo abrir la versión nueva")?;
    // Sin soltarla: el sistema la cierra al terminar este proceso.
    std::mem::forget(child.stdin.take());
    Ok(())
}

/// En la app nueva, antes de nada: espera a que se cierre la anterior y borra,
/// en segundo plano, sus archivos.
pub fn finish() {
    let (closed, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        let _ = closed.send(());
    });
    if wait.recv_timeout(EXIT_WAIT).is_err() {
        log::warn!("Actualización: la versión anterior tarda en cerrarse; se sigue sin esperar");
    }
    let Some(work) = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join(WORK_FOLDER))) else { return };
    std::thread::spawn(move || clean_up(&work));
}

fn clean_up(work: &Path) {
    let mut last = None;
    for _ in 0..CLEANUP_TRIES {
        match std::fs::remove_dir_all(work) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            // El antivirus o el proceso anterior aún pueden tener un archivo abierto.
            Err(e) => last = Some(e),
        }
        std::thread::sleep(CLEANUP_PAUSE);
    }
    if let Some(e) = last {
        log::warn!("Actualización: no se pudieron borrar los archivos anteriores: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, data: &str) -> File {
        File { name: name.into(), data: data.into() }
    }

    fn app_folder() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Mi Escenaria.exe");
        std::fs::write(&exe, "vieja").unwrap();
        std::fs::write(dir.path().join("LICENSE"), "vieja").unwrap();
        std::fs::write(dir.path().join("mis notas.txt"), "del usuario").unwrap();
        (dir, exe)
    }

    fn text(dir: &tempfile::TempDir, name: &str) -> String {
        std::fs::read_to_string(dir.path().join(name)).unwrap()
    }

    #[test]
    fn swaps_the_app_files_and_keeps_the_rest() {
        let (dir, exe) = app_folder();
        let staged = stage_for(vec![file(EXECUTABLE, "nueva"), file("LICENSE", "nueva"), file("EXTRA", "nueva")], exe).unwrap();
        assert_eq!(text(&dir, "Mi Escenaria.exe"), "vieja", "preparar no cambia nada");
        staged.swap().unwrap();
        for name in ["Mi Escenaria.exe", "LICENSE", "EXTRA"] {
            assert_eq!(text(&dir, name), "nueva", "{name}");
        }
        assert_eq!(text(&dir, "mis notas.txt"), "del usuario");
        assert!(!dir.path().join(EXECUTABLE).exists(), "conserva el nombre que le puso el usuario");
        clean_up(&dir.path().join(WORK_FOLDER));
        assert!(!dir.path().join(WORK_FOLDER).exists());
    }

    #[test]
    fn a_failed_swap_restores_everything() {
        let (dir, exe) = app_folder();
        let staged = stage_for(vec![file(EXECUTABLE, "nueva"), file("EXTRA", "nueva"), file("LICENSE", "nueva")], exe).unwrap();
        std::fs::remove_file(dir.path().join(WORK_FOLDER).join("new").join("LICENSE")).unwrap();
        assert!(staged.swap().is_err());
        assert_eq!(text(&dir, "Mi Escenaria.exe"), "vieja");
        assert_eq!(text(&dir, "LICENSE"), "vieja");
        assert!(!dir.path().join("EXTRA").exists(), "lo que no estaba no se queda");
    }

    #[test]
    fn a_new_version_that_does_not_open_is_undone() {
        // «nueva» no es un ejecutable de verdad: Windows no puede abrirlo.
        let (dir, exe) = app_folder();
        let staged = stage_for(vec![file(EXECUTABLE, "nueva")], exe).unwrap();
        assert!(staged.install_and_relaunch().is_err());
        assert_eq!(text(&dir, "Mi Escenaria.exe"), "vieja");
    }
}
